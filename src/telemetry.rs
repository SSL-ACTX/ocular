// telemetry.rs
use crate::model::{CodeMeta, PerfettoEvent, TraceEvent, TraceStats};
use crate::state::{
    get_exclude_patterns, get_include_patterns, get_ts_from_tsc, is_perfetto_enabled,
    DEINSTRUMENT_THRESHOLD, EVENT_QUEUE, FREE_QUEUE, IS_PRECISE, IS_RUNNING,
};
use colored::Colorize;
use pyo3::prelude::*;
use pyo3::types::PyDict;

const HOT_TRACE_EXPORT: bool = false;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

pub fn telemetry_worker() {
    let queue = EVENT_QUEUE
        .get()
        .expect("EVENT_QUEUE must be initialized before worker starts");
    let mut processed_events: u64 = 0;

    let mut code_registry: HashMap<usize, CodeMeta> = HashMap::new();
    let mut code_hot_hits: HashMap<usize, u64> = HashMap::new();
    let mut call_stack: Vec<(usize, i32, u64)> = Vec::with_capacity(64);

    let mut current_trace_keys: Vec<(usize, i32)> = Vec::with_capacity(256);
    let mut current_trace_tscs: Vec<u64> = Vec::with_capacity(256);
    let mut current_trace_cycles: u64 = 0;

    let mut hot_traces: HashMap<Vec<(usize, i32)>, TraceStats> = HashMap::new();
    let mut perfetto_events: Vec<PerfettoEvent> = Vec::with_capacity(10_000);

    while IS_RUNNING.load(std::sync::atomic::Ordering::Relaxed) || !queue.is_empty() {
        if let Some(mut batch) = queue.pop() {
            for event in batch.drain(..) {
                processed_events += 1;

                match event {
                    TraceEvent::PyStart {
                        code,
                        code_ptr,
                        lasti,
                        tsc,
                    } => {
                        if let Entry::Vacant(e) = code_registry.entry(code_ptr) {
                            if let Some(code_obj) = code {
                                Python::attach(|py| {
                                    let bound_code = code_obj.bind(py);

                                    let func_name = bound_code
                                        .getattr("co_name")
                                        .and_then(|n| n.extract::<String>())
                                        .unwrap_or_else(|_| "unknown".to_string());

                                    let mut base_opcodes = HashMap::new();
                                    let mut valid_offsets = Vec::new();

                                    if let Ok(dis) = py.import("dis") {
                                        let kwargs = PyDict::new(py);
                                        let _ = kwargs.set_item("adaptive", false);

                                        if let Ok(instructions) = dis.call_method(
                                            "get_instructions",
                                            (bound_code,),
                                            Some(&kwargs),
                                        ) {
                                            if let Ok(iter) = instructions.try_iter() {
                                                for inst in iter.flatten() {
                                                    let offset = inst
                                                        .getattr("offset")
                                                        .ok()
                                                        .and_then(|o| o.extract::<i32>().ok());
                                                    let opname = inst
                                                        .getattr("opname")
                                                        .ok()
                                                        .and_then(|o| o.extract::<String>().ok());
                                                    let arg = inst
                                                        .getattr("arg")
                                                        .ok()
                                                        .and_then(|o| o.extract::<i32>().ok());
                                                    let argrepr = inst
                                                        .getattr("argrepr")
                                                        .ok()
                                                        .and_then(|o| o.extract::<String>().ok());
                                                    let starts_line = inst
                                                        .getattr("starts_line")
                                                        .ok()
                                                        .and_then(|o| o.extract::<i32>().ok());
                                                    let is_jump_target = inst
                                                        .getattr("is_jump_target")
                                                        .ok()
                                                        .and_then(|o| o.extract::<bool>().ok())
                                                        .unwrap_or(false);

                                                    if let (Some(off), Some(name)) =
                                                        (offset, opname)
                                                    {
                                                        base_opcodes.insert(
                                                            off,
                                                            crate::model::InstMeta {
                                                                opname: name,
                                                                arg,
                                                                argrepr,
                                                                starts_line,
                                                                is_jump_target,
                                                            },
                                                        );
                                                        valid_offsets.push(off);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    valid_offsets.sort();

                                    let filename = bound_code
                                        .getattr("co_filename")
                                        .and_then(|f| f.extract::<String>())
                                        .unwrap_or_else(|_| "<unknown>".to_string());
                                    let firstlineno = bound_code
                                        .getattr("co_firstlineno")
                                        .and_then(|f| f.extract::<i32>())
                                        .unwrap_or(-1);

                                    e.insert(CodeMeta {
                                        name: func_name,
                                        code_obj: code_obj.clone_ref(py),
                                        base_opcodes,
                                        valid_offsets,
                                        filename,
                                        firstlineno,
                                    });
                                });
                            }
                        }

                        call_stack.push((code_ptr, lasti, tsc));

                        if is_perfetto_enabled() {
                            let name = code_registry
                                .get(&code_ptr)
                                .map(|m| m.name.clone())
                                .unwrap_or_else(|| "unknown".to_string());

                            let mut event_args = HashMap::new();
                            event_args.insert("code_ptr".to_string(), format!("{}", code_ptr));
                            perfetto_events.push(PerfettoEvent {
                                name,
                                cat: "function".to_string(),
                                ph: "B".to_string(),
                                ts: get_ts_from_tsc(tsc),
                                pid: 1,
                                tid: 1,
                                args: Some(event_args),
                            });
                        }
                    }
                    TraceEvent::Instruction {
                        code_ptr,
                        lasti,
                        tsc,
                    } => {
                        current_trace_keys.push((code_ptr, lasti));
                        current_trace_tscs.push(tsc);
                    }
                    TraceEvent::Jump {
                        code_ptr,
                        from_lasti,
                        to_lasti,
                        tsc,
                    } => {
                        if let Some(top) = call_stack.last_mut() {
                            if top.0 == code_ptr {
                                let start_pc = top.1;
                                let last_tsc = top.2;
                                let is_precise =
                                    IS_PRECISE.load(std::sync::atomic::Ordering::Relaxed);

                                if !is_precise {
                                    if let Some(meta) = code_registry.get(&code_ptr) {
                                        let start_idx = meta
                                            .valid_offsets
                                            .binary_search(&start_pc)
                                            .unwrap_or_else(|i| i);
                                        let end_idx = meta
                                            .valid_offsets
                                            .binary_search(&from_lasti)
                                            .unwrap_or_else(|i| i);

                                        for i in start_idx..=end_idx {
                                            if i < meta.valid_offsets.len() {
                                                let offset = meta.valid_offsets[i];
                                                if offset >= start_pc && offset <= from_lasti {
                                                    current_trace_keys.push((code_ptr, offset));
                                                    current_trace_tscs.push(0);
                                                }
                                            }
                                        }
                                    }
                                }

                                let block_cycles = tsc.saturating_sub(last_tsc);
                                current_trace_cycles += block_cycles;

                                top.1 = to_lasti;
                                top.2 = tsc;

                                if to_lasti < from_lasti && !current_trace_keys.is_empty() {
                                    let len = current_trace_keys.len();

                                    if let Some(stats) = hot_traces.get_mut(&current_trace_keys) {
                                        stats.hits += 1;
                                        if is_precise {
                                            for i in 0..len {
                                                let current_tsc = current_trace_tscs[i];
                                                let next_tsc = if i + 1 < len {
                                                    current_trace_tscs[i + 1]
                                                } else {
                                                    tsc
                                                };
                                                stats.cycles[i] +=
                                                    next_tsc.saturating_sub(current_tsc);
                                            }
                                        } else {
                                            let avg = current_trace_cycles / len as u64;
                                            for cycle in stats.cycles.iter_mut().take(len) {
                                                *cycle += avg;
                                            }
                                        }
                                    } else {
                                        let mut cycles = vec![0; len];
                                        if is_precise {
                                            for i in 0..len {
                                                let current_tsc = current_trace_tscs[i];
                                                let next_tsc = if i + 1 < len {
                                                    current_trace_tscs[i + 1]
                                                } else {
                                                    tsc
                                                };
                                                cycles[i] = next_tsc.saturating_sub(current_tsc);
                                            }
                                        } else {
                                            let avg = current_trace_cycles / len as u64;
                                            for cycle in cycles.iter_mut().take(len) {
                                                *cycle = avg;
                                            }
                                        }
                                        hot_traces.insert(
                                            current_trace_keys.clone(),
                                            TraceStats { hits: 1, cycles },
                                        );
                                    }

                                    *code_hot_hits.entry(code_ptr).or_insert(0) += 1;

                                    if is_perfetto_enabled() {
                                        let name = code_registry
                                            .get(&code_ptr)
                                            .map(|m| m.name.clone())
                                            .unwrap_or_else(|| "unknown".to_string());
                                        let mut args = HashMap::new();
                                        args.insert("uOps".to_string(), len.to_string());
                                        args.insert("code_ptr".to_string(), code_ptr.to_string());

                                        perfetto_events.push(PerfettoEvent {
                                            name: format!("{} (Loop)", name),
                                            cat: "loop".to_string(),
                                            ph: "i".to_string(),
                                            ts: get_ts_from_tsc(tsc),
                                            pid: 1,
                                            tid: 1,
                                            args: Some(args),
                                        });
                                    }

                                    current_trace_keys.clear();
                                    current_trace_tscs.clear();
                                    current_trace_cycles = 0;
                                }
                            }
                        }
                    }
                    TraceEvent::PyReturn { code_ptr, tsc } => {
                        if let Some((top_code_ptr, _, _)) = call_stack.last() {
                            if *top_code_ptr == code_ptr {
                                call_stack.pop();
                            } else {
                                while let Some(top) = call_stack.last() {
                                    if top.0 == code_ptr {
                                        call_stack.pop();
                                        break;
                                    }
                                    call_stack.pop();
                                }
                            }
                        }

                        current_trace_keys.clear();
                        current_trace_tscs.clear();
                        current_trace_cycles = 0;

                        if is_perfetto_enabled() {
                            let name = code_registry
                                .get(&code_ptr)
                                .map(|m| m.name.clone())
                                .unwrap_or_else(|| "unknown".to_string());

                            let mut event_args = HashMap::new();
                            event_args.insert("code_ptr".to_string(), code_ptr.to_string());
                            perfetto_events.push(PerfettoEvent {
                                name,
                                cat: "function".to_string(),
                                ph: "E".to_string(),
                                ts: get_ts_from_tsc(tsc),
                                pid: 1,
                                tid: 1,
                                args: Some(event_args),
                            });
                        }
                    }
                }
            }

            if let Some(free_q) = FREE_QUEUE.get() {
                let _ = free_q.push(batch);
            }
        } else if IS_RUNNING.load(std::sync::atomic::Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(1));
        }
    }

    println!(
        " {} Telemetry worker gracefully exited. Processed {} events.",
        "ℹ".blue().bold(),
        processed_events.to_string().cyan()
    );

    if is_perfetto_enabled() {
        #[cfg(feature = "perfetto")]
        {
            if let Ok(file) = File::create("ocular_trace.json") {
                let writer = BufWriter::new(file);
                if serde_json::to_writer(writer, &perfetto_events).is_ok() {
                    println!(
                        " {} {} timeline exported to '{}'",
                        "✔".green().bold(),
                        "Perfetto".magenta(),
                        "ocular_trace.json".cyan()
                    );
                }
            }
        }

        #[cfg(not(feature = "perfetto"))]
        {
            println!(" {} Perfetto tracing enabled at runtime, but crate built without {} feature; no JSON export.", "⚠".yellow().bold(), "perfetto".red());
        }
    }

    let mode_label = if IS_PRECISE.load(Ordering::Relaxed) {
        "precise"
    } else {
        "adaptive"
    };
    let perfetto_active = is_perfetto_enabled();
    let deinstrument_threshold = DEINSTRUMENT_THRESHOLD.load(Ordering::Relaxed);
    let exclude_patterns = get_exclude_patterns();
    let include_patterns = get_include_patterns();

    println!(
        "\n  {} {}",
        "🧭".bold(),
        "Ocular Telemetry UI".bold().white()
    );
    println!("  {}", "━".repeat(60).truecolor(100, 100, 100));

    let threads = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    println!(
        "  {:<12} {:<20} {:<12} {:<20}",
        "Mode:".dimmed(),
        mode_label.cyan(),
        "Perfetto:".dimmed(),
        if perfetto_active {
            "enabled".green()
        } else {
            "disabled".red()
        }
    );
    println!(
        "  {:<12} {:<20} {:<12} {:<20}",
        "Threshold:".dimmed(),
        deinstrument_threshold.to_string().yellow(),
        "Threads:".dimmed(),
        threads.to_string().blue()
    );

    if !exclude_patterns.is_empty() || !include_patterns.is_empty() {
        println!("  {}", "─".repeat(60).truecolor(60, 60, 60));
        if !exclude_patterns.is_empty() {
            println!("  {:<12} {:?}", "Exclude:".dimmed(), exclude_patterns);
        }
        if !include_patterns.is_empty() {
            println!("  {:<12} {:?}", "Include:".dimmed(), include_patterns);
        }
    }
    println!("  {}\n", "━".repeat(60).truecolor(100, 100, 100));

    if let Some((top_trace, stats)) = hot_traces.into_iter().max_by_key(|entry| entry.1.hits) {
        let user_codes: Vec<_> = code_hot_hits
            .iter()
            .filter_map(|(&c_ptr, &hits)| {
                code_registry.get(&c_ptr).and_then(|meta| {
                    let is_std = meta.filename.starts_with("/usr")
                        || meta.filename.contains("<frozen importlib")
                        || meta.filename.contains("<string>");
                    if !is_std {
                        Some((c_ptr, hits, meta.name.as_str(), meta.filename.as_str()))
                    } else {
                        None
                    }
                })
            })
            .collect();

        let selected_code = user_codes
            .iter()
            .max_by_key(|(_, hits, _, _)| *hits)
            .map(|(c_ptr, _, _, _)| *c_ptr)
            .or_else(|| {
                code_hot_hits
                    .iter()
                    .max_by_key(|entry| entry.1)
                    .map(|(cp, _)| *cp)
            });

        if let Some(c_ptr) = selected_code {
            let func_name = code_registry
                .get(&c_ptr)
                .map(|m| m.name.as_str())
                .unwrap_or("unknown");
            println!(
                "  {} {} {}",
                "🎯".bold(),
                "Top Hot Trace:".bold(),
                func_name.bright_green()
            );
            println!("  {:<12} 0x{:x}", "Address:".dimmed(), c_ptr);
        }

        if let Some((&c_ptr, &hits)) = code_hot_hits.iter().max_by_key(|entry| entry.1) {
            let _func_name = code_registry
                .get(&c_ptr)
                .map(|m| m.name.as_str())
                .unwrap_or("unknown");
            println!(
                "  {:<12} {} hits",
                "Intensity:".dimmed(),
                hits.to_string().yellow()
            );
        }

        println!(
            "  {:<12} {} uOps",
            "Length:".dimmed(),
            top_trace.len().to_string().blue()
        );
        println!(
            "  {:<12} {}",
            "Hits:".dimmed(),
            stats.hits.to_string().bright_yellow()
        );
        println!("\n  {}", "Trace Disassembly".bold().underline());

        let table_header = format!(
            "  {:>3}  {:<18} {:>4} {:>4}  {:<40} {:<4} {:<15} {:<15}",
            "#".dimmed(),
            "Address".dimmed(),
            "Line".dimmed(),
            "Lbl".dimmed(),
            "Instruction".dimmed(),
            "Arg".dimmed(),
            "Repr".dimmed(),
            "Latency".dimmed()
        );
        println!("{}", table_header);
        println!(
            "  {}",
            "─".repeat(table_header.len() - 2).truecolor(80, 80, 80)
        );

        let mut trace_dump_lines = Vec::new();
        let is_precise = IS_PRECISE.load(std::sync::atomic::Ordering::Relaxed);

        if let Some((&c_ptr, &code_hits)) = code_hot_hits.iter().max_by_key(|entry| entry.1) {
            let code_info = code_registry
                .get(&c_ptr)
                .map(|m| format!("{} ({}:{})", m.name, m.filename, m.firstlineno))
                .unwrap_or_else(|| "unknown".to_string());
            trace_dump_lines.push("Ocular Hot Trace Dump".to_string());
            trace_dump_lines.push(format!(
                "Active hot code: 0x{:x} -> {} hits: {}",
                c_ptr, code_info, code_hits
            ));
        } else {
            trace_dump_lines.push("Ocular Hot Trace Dump".to_string());
        }

        trace_dump_lines.push(format!("Length: {} uOps", top_trace.len()));
        trace_dump_lines.push(format!("Hits:   {}", stats.hits));
        trace_dump_lines.push("------------------------------------------------".to_string());

        let mut offset_to_label: HashMap<i32, String> = HashMap::new();
        let mut label_counter = 1;

        // Pre-compute jump labels for the UI
        if let Some(c_ptr) = selected_code {
            if let Some(meta) = code_registry.get(&c_ptr) {
                for &offset in &meta.valid_offsets {
                    if let Some(inst) = meta.base_opcodes.get(&offset) {
                        if inst.is_jump_target {
                            offset_to_label.insert(offset, format!("L{}", label_counter));
                            label_counter += 1;
                        }
                    }
                }
            }
        }

        let mut last_printed_line = -1;

        Python::attach(|py| {
            let mut disassembly_cache: HashMap<usize, HashMap<i32, String>> = HashMap::new();
            let dis_module = py.import("dis").ok();

            for (idx, (c_ptr, lasti)) in top_trace.into_iter().enumerate() {
                let mut opcode_base = "UNKNOWN".to_string();
                let mut opcode_quickened = "UNKNOWN".to_string();
                let mut arg_val = None;
                let mut arg_repr = None;
                let mut starts_line = None;

                if let Some(meta) = code_registry.get(&c_ptr) {
                    if let Some(inst_meta) = meta.base_opcodes.get(&lasti) {
                        opcode_base = inst_meta.opname.clone();
                        arg_val = inst_meta.arg;
                        arg_repr = inst_meta.argrepr.clone();
                        starts_line = inst_meta.starts_line;
                    }

                    let inst_map = disassembly_cache.entry(c_ptr).or_insert_with(|| {
                        let mut map = HashMap::new();
                        if let Some(dis) = &dis_module {
                            let kwargs = PyDict::new(py);
                            let _ = kwargs.set_item("adaptive", true);

                            // Python 3.14+ safety catch for instrumented disassemblies
                            let mut dis_result = dis.call_method(
                                "get_instructions",
                                (meta.code_obj.bind(py),),
                                Some(&kwargs),
                            );

                            if dis_result.is_err() {
                                let fallback_kwargs = PyDict::new(py);
                                let _ = fallback_kwargs.set_item("adaptive", false);
                                dis_result = dis.call_method(
                                    "get_instructions",
                                    (meta.code_obj.bind(py),),
                                    Some(&fallback_kwargs),
                                );
                            }

                            if let Ok(instructions) = dis_result {
                                if let Ok(iter) = instructions.try_iter() {
                                    for inst in iter.flatten() {
                                        let offset = inst
                                            .getattr("offset")
                                            .ok()
                                            .and_then(|o| o.extract::<i32>().ok());
                                        let opname = inst
                                            .getattr("opname")
                                            .ok()
                                            .and_then(|o| o.extract::<String>().ok());
                                        if let (Some(off), Some(name)) = (offset, opname) {
                                            map.insert(off, name);
                                        }
                                    }
                                }
                            }
                        }
                        map
                    });

                    opcode_quickened = inst_map
                        .get(&lasti)
                        .cloned()
                        .map(|n| n.replace("INSTRUMENTED_", ""))
                        .unwrap_or_else(|| opcode_base.clone());
                }

                let avg_cycles = stats.cycles[idx] / stats.hits;
                let is_specialized = opcode_base != opcode_quickened;

                let transition_display = if is_specialized {
                    format!(
                        "{} {} {}",
                        opcode_base.dimmed(),
                        "→".truecolor(100, 100, 100),
                        opcode_quickened.bright_white().bold()
                    )
                } else {
                    opcode_base.white().to_string()
                };

                let transition_plain = if is_specialized {
                    format!("{} -> {}", opcode_base, opcode_quickened)
                } else {
                    opcode_base.to_string()
                };

                let line_prefix = if let Some(line) = starts_line {
                    if line != last_printed_line {
                        last_printed_line = line;
                        format!("{:>3}", line).yellow().to_string()
                    } else {
                        "   ".normal().to_string()
                    }
                } else {
                    "   ".normal().to_string()
                };

                let label_prefix = if let Some(label) = offset_to_label.get(&lasti) {
                    format!("{:>3}:", label).magenta().to_string()
                } else {
                    "    ".normal().to_string()
                };

                let arg_str = if let Some(arg) = arg_val {
                    format!("{:<3}", arg).cyan().to_string()
                } else {
                    "   ".normal().to_string()
                };

                // Transform "to 18" -> "to L2" for UI matching
                let (argrepr_raw, argrepr_str) = if let Some(repr) = arg_repr {
                    if let Some(stripped) = repr.strip_prefix("to ") {
                        if let Ok(target_offset) = stripped.parse::<i32>() {
                            if let Some(lbl) = offset_to_label.get(&target_offset) {
                                let r = format!("(to {})", lbl);
                                let d = r.dimmed().to_string();
                                (r, d)
                            } else {
                                let r = format!("({})", repr);
                                let d = r.dimmed().to_string();
                                (r, d)
                            }
                        } else {
                            let r = format!("({})", repr);
                            let d = r.dimmed().to_string();
                            (r, d)
                        }
                    } else {
                        let r = format!("({})", repr);
                        let d = r.dimmed().to_string();
                        (r, d)
                    }
                } else {
                    ("".to_string(), "".to_string())
                };

                let cycle_color = if avg_cycles > 50 {
                    "red"
                } else if avg_cycles > 10 {
                    "yellow"
                } else {
                    "green"
                };

                let latency_display = if !is_precise {
                    format!("~{} cycles (avg block latency)", avg_cycles)
                        .color(cycle_color)
                        .to_string()
                } else {
                    format!("~{} cycles", avg_cycles)
                        .color(cycle_color)
                        .to_string()
                };

                println!(
                    "  {:>3}  {:<18}  {} {}  {:<50} {:<4} {:<15} {}",
                    idx.to_string().dimmed(),
                    format!("0x{:x}", c_ptr).truecolor(100, 100, 100),
                    line_prefix,
                    label_prefix,
                    transition_display,
                    arg_str,
                    argrepr_str,
                    latency_display
                );

                let plain_line = format!(
                    "{:>3} 0x{:016x}  {:>3} {:>4}  {:<40} {:<4} {:<15} | ~{} cycles",
                    idx,
                    c_ptr,
                    starts_line.unwrap_or(-1),
                    offset_to_label.get(&lasti).cloned().unwrap_or_default(),
                    transition_plain,
                    arg_val.unwrap_or(-1),
                    argrepr_raw,
                    avg_cycles
                );
                trace_dump_lines.push(plain_line);
            }
        });

        println!("  {}", "━".repeat(60).truecolor(100, 100, 100));

        if HOT_TRACE_EXPORT {
            if let Ok(file) = File::create("ocular_hot_trace.txt") {
                let mut writer = BufWriter::new(file);
                for line in trace_dump_lines {
                    let _ = writeln!(writer, "{}", line);
                }
                println!(
                    "  {} Hot trace disassembly exported to '{}'",
                    "📄".bold(),
                    "ocular_hot_trace.txt".cyan()
                );
            }
        }
    } else {
        println!("  {} No hot traces (loops) detected.", "ℹ".blue().bold());
    }
}
