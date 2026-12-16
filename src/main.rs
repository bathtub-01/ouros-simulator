mod error;
mod hardware;
mod hw_module;

use clap::{Parser, ValueEnum};
use indicatif::ParallelProgressIterator;
use rayon::prelude::*;
use std::cmp::max;
use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::prelude::*;
use std::io::{Error, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use hardware::ouros::config::{BIG_HEAP, DLV_GC, GC_AT, SMALL_HEAP};
use hardware::ouros::ouros_core::OurosCore;
use hardware::ouros::ouros_mesh::OurosMesh;
use hardware::ouros::processing_element::ProcessingElement;
use hardware::ouros::program::{app_length, ActiveApp, App, Atom, Program};

use hardware::ouros::benchmarks::{self, *};
use hw_module::HwModule;

/// Host wall-clock time, not simulated processor time.
fn print_simulation_time(
    name: &str,
    pe_count: usize,
    heap_size: usize,
    detail_lv: u8,
    elapsed: Duration,
    status: &str,
) {
    println!(
        "Simulation time | program={name:<12} | PEs={pe_count} | heap/PE={heap_size} | detail={detail_lv} | {status} | {:.6} s",
        elapsed.as_secs_f64(),
    );
}

fn simulate(
    name: &str,
    prog: &Program,
    detail_lv: u8,
    heap_size: usize,
    gc_at: f32,
) -> Result<(OurosCore, u32), error::Simulation> {
    // Measure construction and all ticks, but not post-run stats or file I/O.
    let start = Instant::now();
    let result = simulate_inner(prog, detail_lv, heap_size, gc_at);
    let elapsed = start.elapsed();
    let status = match &result {
        Ok((core, _)) if core.done() => "completed",
        Ok(_) => "stopped",
        Err(_) => "error",
    };
    print_simulation_time(name, 1, heap_size, detail_lv, elapsed, status);
    result
}

fn simulate_inner(
    prog: &Program,
    detail_lv: u8,
    heap_size: usize,
    gc_at: f32,
) -> Result<(OurosCore, u32), error::Simulation> {
    let _span = tracy_client::span!("simulate");
    let mut ouros = OurosCore::new(prog, detail_lv, heap_size, gc_at);
    let mut cycle: u32 = 0;

    ouros.tick().map_err(error::Simulation::StringError)?;

    // kick start the machine
    ouros.input.start = true;
    ouros.tick().map_err(error::Simulation::StringError)?;
    ouros.input.start = false;

    loop {
        if cycle >= 1_000_000_000 {
            return Err(error::Simulation::StringError(
                "exceeded cycle limit".to_string(),
            ));
        }
        if ouros.done() || cycle == 900_000_000 {
            break;
        }
        ouros.tick().map_err(error::Simulation::StringError)?;
        cycle += 1;
    }

    Ok((ouros, cycle))
}

fn compress(oapp: &Option<ActiveApp>) -> String {
    match oapp {
        None => "empty".to_string(),
        Some(app) => {
            let app_str = app
                .load
                .iter()
                .take(app_length(&app.load))
                .map(|x| x.to_string())
                .collect::<Vec<String>>()
                .join(", ");
            format!("{}-[{}]", app.stack_idx, app_str)
        }
    }
}

fn chunk_threads(threads: &[(u8, u8)], chunk_size: usize) -> Vec<(f32, f32)> {
    threads
        .chunks(chunk_size)
        .map(|chunk| {
            let occupied = chunk
                .iter()
                .fold((0, 0), |(a, b), (c, d)| (a + *c as u32, b + *d as u32));
            (
                occupied.0 as f32 / chunk.len() as f32,
                occupied.1 as f32 / chunk.len() as f32,
            )
        })
        .collect()
}

fn chunk_rate(bpc: &[bool], chunk_size: usize) -> Vec<f32> {
    bpc.chunks(chunk_size)
        .map(|chunk| {
            let busy_count = chunk.iter().filter(|&&b| b).count();
            busy_count as f32 / chunk.len() as f32
        })
        .collect()
}

fn chunk_util(util: &[u8], chunk_size: usize) -> Vec<f32> {
    util.chunks(chunk_size)
        .map(|chunk| {
            let sum: u32 = chunk.iter().rfold(0, |a, b| a + *b as u32);
            sum as f32 / chunk.len() as f32
        })
        .collect()
}

fn write_threads() -> std::io::Result<()> {
    Ok(())
}

fn write_busy_rate(file: &mut File, data: &[f32], chunk_size: usize) -> std::io::Result<()> {
    writeln!(file, "time,rate")?;
    for (i, t) in data.iter().enumerate() {
        writeln!(file, "{},{:.2}", i * chunk_size + chunk_size / 2, t * 100.0)?;
    }
    Ok(())
}

fn percent_of(v: u32, total: u32) -> f32 {
    (v as f32 / total as f32) * 100.0
}

const DIR_SIMU_OUT: &str = "simu-out/";

/// inspect a program with full stat details
fn inspect_prog(name: &str, prog: &Program) -> Result<(), error::InspectionMode> {
    let log_path = Path::new(DIR_SIMU_OUT).join("log.txt");
    let threads_path = Path::new(DIR_SIMU_OUT).join("threads.csv");
    let red_rate_path = Path::new(DIR_SIMU_OUT).join("red-rate.csv");
    let alu_rate_path = Path::new(DIR_SIMU_OUT).join("alu-rate.csv");
    let dhp_rate_path = Path::new(DIR_SIMU_OUT).join("dhp-rate.csv");
    let gc_mreq_rate_path = Path::new(DIR_SIMU_OUT).join("gc-mutator-requst-rate.csv");
    let buffer_util_path = Path::new(DIR_SIMU_OUT).join("buffer-util.csv");
    let stm_dist_path = Path::new(DIR_SIMU_OUT).join("stm-dist.csv");

    fs::create_dir_all(DIR_SIMU_OUT).map_err(error::InspectionMode::InitIO)?;

    let mut log = File::create(log_path).map_err(error::InspectionMode::InitIO)?;
    let mut threads = File::create(threads_path).map_err(error::InspectionMode::InitIO)?;
    let mut red_rate = File::create(red_rate_path).map_err(error::InspectionMode::InitIO)?;
    let mut alu_rate = File::create(alu_rate_path).map_err(error::InspectionMode::InitIO)?;
    let mut dhp_rate = File::create(dhp_rate_path).map_err(error::InspectionMode::InitIO)?;
    let mut gc_mreq_rate =
        File::create(gc_mreq_rate_path).map_err(error::InspectionMode::InitIO)?;
    let mut buffer_util = File::create(buffer_util_path).map_err(error::InspectionMode::InitIO)?;
    let mut stm_dist = File::create(stm_dist_path).map_err(error::InspectionMode::InitIO)?;

    let (ouros, runtime_cycles) =
        simulate(name, prog, u8::MAX, SMALL_HEAP, GC_AT).map_err(error::InspectionMode::Simulation)?;
    let stats = ouros.get_stat();

    println!(
        "==== Simulation done! Cycles consumed: {} ====",
        runtime_cycles
    );

    // write log
    writeln!(log, "==================== SUMMARY =====================")
        .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "     Simulation done! Cycles consumed: {}, Avg. threads: {}",
        runtime_cycles,
        stats
            .dheap_stat
            .work_threads
            .iter()
            .fold(0 as f64, |acc, e| acc + e.1 as f64)
            / stats.dheap_stat.work_threads.len() as f64
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "       Reducer busy cycles: {} ({:.2}%)",
        stats.reducer_stat.busy_cycles,
        percent_of(stats.reducer_stat.busy_cycles, runtime_cycles)
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "         ALU busy cycles: {} ({:.2}%)",
        stats.alu_stat.busy_cycles,
        percent_of(stats.alu_stat.busy_cycles, runtime_cycles)
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "Heap memory accesses: {} (a_read {}, a_write {}, b_read {}, b_write {})",
        stats.mem_stat.a_reads
            + stats.mem_stat.a_writes
            + stats.mem_stat.b_reads
            + stats.mem_stat.b_writes,
        stats.mem_stat.a_reads,
        stats.mem_stat.a_writes,
        stats.mem_stat.b_reads,
        stats.mem_stat.b_writes,
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "heap allocations: {} | heap update: {} | avoided: {}",
        stats.gc_stat.allocations, stats.dheap_stat.heap_update, stats.dheap_stat.update_avoided
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(log, "==================== GC STATS ====================")
        .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "GC rounds: {} | 1-bit ref count recycle: {} | GC feedbacks: {} ({} shadowed)",
        stats.gc_stat.gc_rounds,
        stats.gc_stat.immediate_reuse,
        stats.gc_stat.feedbacks,
        stats.gc_stat.feedbacks_shadowed
    )
    .map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "GC stalls (Reducer): {} ({:.2}%, longest {}) | GC stalls (DHeap): {} ({:.2}%, longest {}) ",
        stats.reducer_stat.gc_stall_cycles,
        percent_of(stats.reducer_stat.gc_stall_cycles, runtime_cycles),
        stats.reducer_stat.gc_longest_stall,
        stats.dheap_stat.gc_stall_cycles,
        percent_of(stats.dheap_stat.gc_stall_cycles, runtime_cycles),
        stats.dheap_stat.gc_longest_stall
    ).map_err(error::InspectionMode::OutputIO)?;
    writeln!(
        log,
        "peak workset size: {} (heap size {:.2}x) | cycles on marking: {} ({:?})",
        stats.peak_workset_size,
        (SMALL_HEAP as f32) / (stats.peak_workset_size as f32),
        stats.gc_stat.mark_cycles,
        stats.gc_stat.mark_cycles_move
    )
    .map_err(error::InspectionMode::OutputIO)?;
    let gc_mark_reads = stats.gc_stat.cache_hit + stats.gc_stat.cache_miss;
    writeln!(
        log,
        "new apps with ptr: {} | new apps without ptr: {} | gc cache hit: {} ({:.2}%) miss: {} ({:.2}%)",
        stats.reducer_stat.nested_with_ptr,
        stats.reducer_stat.nested_no_ptr,
        stats.gc_stat.cache_hit,
        percent_of(stats.gc_stat.cache_hit, gc_mark_reads),
        stats.gc_stat.cache_miss,
        percent_of(stats.gc_stat.cache_miss, gc_mark_reads),
    ).map_err(error::InspectionMode::OutputIO)?;
    writeln!(log, "============= REGISTER CONTENTS ==================")
        .map_err(error::InspectionMode::OutputIO)?;

    for (i, s) in stats
        .dheap_stat
        .holder_contents
        .iter()
        .zip(&stats.reducer_stat.holder_contents)
        .zip(&stats.alu_stat.holder_contents)
        .zip(&stats.dheap_stat.heap_stm)
        .zip(&stats.dheap_stat.serving_id)
        .map(|((((a, b), c), d), e)| (a, b, c, d, e))
        .enumerate()
    {
        writeln!(
            log,
            "{} dheap[{}-{}]: {} reducer: {} alu: {} | freelist len: {}",
            i,
            s.3,
            s.4,
            compress(s.0),
            compress(s.1),
            compress(s.2),
            stats.gc_stat.free_len[i]
        )
        .map_err(error::InspectionMode::OutputIO)?;
    }

    let points_on_graph = 150;
    let chunk_size = stats.dheap_stat.work_threads.len() / points_on_graph;
    // write thread stats
    writeln!(threads, "time,occupied,active").map_err(error::InspectionMode::OutputIO)?;
    let threads_data = chunk_threads(&stats.dheap_stat.work_threads, chunk_size);
    for (i, t) in threads_data.iter().enumerate() {
        writeln!(
            threads,
            "{},{},{}",
            i * chunk_size + chunk_size / 2,
            t.0,
            t.1
        )
        .map_err(error::InspectionMode::OutputIO)?;
    }

    // write busy rate
    let red_rate_data: Vec<f32> = chunk_rate(&stats.reducer_stat.busy_per_cycle, chunk_size);
    write_busy_rate(&mut red_rate, &red_rate_data, chunk_size)
        .map_err(error::InspectionMode::OutputIO)?;

    let alu_rate_data: Vec<f32> = chunk_rate(&stats.alu_stat.busy_per_cycle, chunk_size);
    write_busy_rate(&mut alu_rate, &alu_rate_data, chunk_size)
        .map_err(error::InspectionMode::OutputIO)?;

    let dhp_rate_data: Vec<f32> = chunk_rate(&stats.dheap_stat.busy_per_cycle, chunk_size);
    write_busy_rate(&mut dhp_rate, &dhp_rate_data, chunk_size)
        .map_err(error::InspectionMode::OutputIO)?;

    let gc_mreq_rate_data: Vec<f32> = chunk_rate(&stats.gc_stat.m_request_per_cycle, chunk_size);
    write_busy_rate(&mut gc_mreq_rate, &gc_mreq_rate_data, chunk_size)
        .map_err(error::InspectionMode::OutputIO)?;

    // write buffer utilisation
    writeln!(
        buffer_util,
        "time,alu_0,alu_1,alu_2,dheap_a_0,dheap_a_1,dheap_a_2,dheap_a_3,dheap_b,,reducer_0,reducer_1,reducer_2,reducer_3"
    ).map_err(error::InspectionMode::OutputIO)?;
    let buffer_util_data = stats
        .fifos_stat
        .map(|s| chunk_util(&s.length_per_cycle, chunk_size));
    for i in 0..buffer_util_data[0].len() {
        writeln!(
            buffer_util,
            "{},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2}",
            i * chunk_size + chunk_size / 2,
            buffer_util_data[0][i],
            buffer_util_data[1][i],
            buffer_util_data[2][i],
            buffer_util_data[3][i],
            buffer_util_data[4][i],
            buffer_util_data[5][i],
            buffer_util_data[6][i],
            buffer_util_data[7][i],
            buffer_util_data[8][i],
            buffer_util_data[9][i],
            buffer_util_data[10][i],
            buffer_util_data[11][i],
        )
        .map_err(error::InspectionMode::OutputIO)?;
    }

    // write stm distributioin
    writeln!(stm_dist, "state,cycles").map_err(error::InspectionMode::OutputIO)?;
    for (s, c) in ["IDLE", "WHNF", "IA", "RESUME"]
        .iter()
        .zip(stats.dheap_stat.stm_cycles)
    {
        writeln!(stm_dist, "{},{}", s, c).map_err(error::InspectionMode::OutputIO)?;
    }

    Ok(())
}

macro_rules! benchmarks {
    ($($name:ident),* $(,)?) => {{
        let mut map = HashMap::new();
        $(
            map.insert(stringify!($name), & $name);
        )*
        map
    }};
}

const DIR_SIMU_OUT_ALL: &str = "simu-out/all/";

/// run the benchmark suite with less stat details
fn run_benchmarks(
    progs: HashMap<&str, &LazyLock<Program>>,
    is_big_prog: bool,
) -> Result<(), error::BenchmarkingMode> {
    let cycle_path = Path::new(DIR_SIMU_OUT_ALL).join("cycles.csv");
    fs::create_dir_all(DIR_SIMU_OUT_ALL).map_err(error::BenchmarkingMode::InitIO)?;
    let mut cycle_file = File::create(cycle_path).map_err(error::BenchmarkingMode::InitIO)?;

    let mut vec: Vec<(&str, &LazyLock<Program>)> = progs.into_iter().collect();
    vec.sort_by_key(|(n, _)| *n);
    let (names, benchmarks): (Vec<&str>, Vec<&LazyLock<Program>>) = vec.into_iter().unzip();
    let results: Vec<_> = benchmarks
        .par_iter()
        .zip(names.par_iter())
        .progress_count(benchmarks.len() as u64)
        .map(|(p, name)| simulate(name, p, 0, SMALL_HEAP, GC_AT))
        .collect::<Result<_, _>>()
        .map_err(error::BenchmarkingMode::Simulation)?;

    for ((core, cycles), n) in results.iter().zip(names) {
        let stat = core.get_stat();
        println!(
            "{:<12} {:>8} cycles {:>8} reductions {:>8} allocations {:>5} peak work set",
            n,
            cycles,
            stat.reducer_stat.reductions + stat.alu_stat.reductions,
            stat.gc_stat.allocations,
            stat.peak_workset_size
        );
        writeln!(cycle_file, "{},{}", n, cycles).map_err(error::BenchmarkingMode::OutputIO)?;
    }

    Ok(())
}

fn run_big_prog(name: &str, prog: &Program) -> Result<(), error::SimulationMode> {
    let (core, cycles) =
        simulate(name, prog, 0, BIG_HEAP, GC_AT).map_err(error::SimulationMode::Simulation)?;
    let stat = core.get_stat();
    println!(
        "finished: {:>8} cycles {:>8} reductions {:>8} allocations {:>5} peak work set",
        cycles,
        stat.reducer_stat.reductions + stat.alu_stat.reductions,
        stat.gc_stat.allocations,
        stat.peak_workset_size
    );
    Ok(())
}

/// Trace only after all PEs and the NoC have advanced successfully. The
/// order of lines within a cycle is presentation order, not sub-cycle timing.
fn tick_fish_trace(mesh: &mut OurosMesh, cycle: u32) -> Result<(), error::Simulation> {
    mesh.tick()
        .map_err(|err| error::Simulation::StringError(format!("FISH TEST cycle {cycle}: {err}")))?;
    for pe in &mut mesh.pes {
        let coord = pe.coordinates();
        for event in pe.take_fish_trace() {
            println!("[cycle {cycle:06}] PE {coord:?} {event}");
        }
    }
    Ok(())
}

fn print_fish_summary(mesh: &OurosMesh) {
    println!("--- FISH summary (moves = donor commits, installed = fellow launches) ---");
    for pe in &mesh.pes {
        let s = pe.fishing.stats;
        let p = &pe.core.spark_pool;
        println!(
            "PE {:?}: offered={} dropped={} queued={} launched={} forwarded={} \
            failed_at_target={} failures_received={} unexpected_failures={} moves={} \
            installed={} outstanding={:?} tx_pending={}",
            pe.coordinates(),
            p.offered,
            p.dropped,
            p.len(),
            s.launched,
            s.forwarded,
            s.failed_at_target,
            s.failures_received,
            s.unexpected_failures,
            s.successes_sent,
            s.successes_received,
            pe.fishing.reservation(),
            pe.fishing.pending_tx().is_some()
        );
    }
}

/// Exercise the real par -> FISH -> MOVE -> install -> thread-0 launch path.
/// Stop *after* a complete mesh tick so all hardware state has committed.
fn run_fish_test(name: &str, prog: &Program) -> Result<(), error::SimulationMode> {
    const HEAP_PER_PE: usize = 16 * 1024;
    const CYCLE_LIMIT: u32 = 100_000;

    let run = || -> Result<(), error::Simulation> {
        use error::Simulation::StringError;

        if prog.heap_img.is_empty()
            || !prog
                .heap_img
                .iter()
                .chain(prog.comb_img.iter())
                .flatten()
                .any(|atom| matches!(atom, Atom::Par))
        {
            return Err(StringError(
                "FISH TEST: missing program image or Par atom; compile FibPar.hs into \
                 src/hardware/ouros/benchmarks/fibpar.rs (static FIBPAR)"
                    .into(),
            ));
        }
        if prog.heap_img.len() >= HEAP_PER_PE {
            return Err(StringError(
                "FISH TEST: program heap image exceeds test heap".into(),
            ));
        }

        // Include mesh construction, startup and the existing per-tick trace.
        // Exclude the final summary and normal error/success reporting.
        let start = Instant::now();
        let mut pes = Vec::with_capacity(4);
        for y in 0..2u8 {
            for x in 0..2u8 {
                pes.push(ProcessingElement::new((x, y), prog, 0, HEAP_PER_PE, GC_AT));
            }
        }
        let mut mesh = OurosMesh::new(2, 2, pes);
        for pe in &mut mesh.pes {
            pe.enable_fish_trace();
            println!(
                "PE {:?}: role={} initial_heap_cells={}",
                pe.coordinates(),
                if pe.core.is_main() { "main" } else { "fellow" },
                if pe.core.is_main() {
                    prog.heap_img.len()
                } else {
                    0
                }
            );
        }
        println!("FISH trace: cycle = completed mesh ticks; addresses are PE-local");
        let outcome = (|| -> Result<(), error::Simulation> {
            // Match standalone startup: one initial tick, one start pulse.
            // All four collectors/AddrBoxes run; only (0,0) receives start.
            tick_fish_trace(&mut mesh, 1)?;
            mesh.pe_mut(0, 0).input.start = true;
            tick_fish_trace(&mut mesh, 2)?;
            mesh.pe_mut(0, 0).input.start = false;

            for cycle in 2..=CYCLE_LIMIT {
                // This counter changes only after receive_success schedules
                // ni_launch. By this point DHeap and NoC have also ticked.
                for pe in &mesh.pes {
                    if !pe.core.is_main() && pe.fishing.stats.successes_received > 0 {
                        if pe.core.thread_zero_empty() || pe.fishing.waiting_for_reply() {
                            return Err(StringError(format!(
                                "FISH TEST FAILED: PE {:?} counted a success without committed thread-0 launch",
                                pe.coordinates(),
                            )));
                        }
                        return Err(error::Simulation::FishTestSucceeded {
                            receiver: pe.coordinates(),
                            cycle,
                        });
                    }
                }
                if mesh.done() {
                    return Err(StringError(format!(
                        "FISH TEST FAILED: main completed at cycle {cycle} before a fellow installed a spark",
                    )));
                }
                if cycle < CYCLE_LIMIT {
                    tick_fish_trace(&mut mesh, cycle + 1)?;
                }
            }
            Err(StringError(format!(
                "FISH TEST FAILED: no migrated spark installed within {CYCLE_LIMIT} cycles",
            )))
        })();
        let elapsed = start.elapsed();
        let status = match &outcome {
            Err(error::Simulation::FishTestSucceeded { .. }) | Ok(()) => "fish-test passed",
            Err(_) => "fish-test failed",
        };
        print_simulation_time(name, 4, HEAP_PER_PE, 0, elapsed, status);
        print_fish_summary(&mesh);
        outcome
    };
    run().map_err(error::SimulationMode::Simulation)
}

const DIR_SIMU_OUT_GC: &str = "simu-out/gc/";

fn vec_to_string<T: std::fmt::Display>(vec: &[T]) -> String {
    vec.iter()
        .map(|item| item.to_string())
        .collect::<Vec<String>>()
        .join(",")
}

/// evaluate the GC behabiour of the benchmarks
fn eval_gc(progs: HashMap<&str, &LazyLock<Program>>) -> Result<(), error::GarbageCollectorMode> {
    let cycle_path = Path::new(DIR_SIMU_OUT_GC).join("cycle.csv");
    let gc_percent_path = Path::new(DIR_SIMU_OUT_GC).join("gc_percent.csv");
    let max_pause_path = Path::new(DIR_SIMU_OUT_GC).join("max_pause.csv");
    let heap_peak_path = Path::new(DIR_SIMU_OUT_GC).join("heap_peak.csv");
    let peak_workset_path = Path::new(DIR_SIMU_OUT_GC).join("peak_workset.csv");
    let gc_rounds_path = Path::new(DIR_SIMU_OUT_GC).join("gc_rounds.csv");

    fs::create_dir_all(DIR_SIMU_OUT_GC).map_err(error::GarbageCollectorMode::InitIO)?;

    let mut cycle_file = File::create(cycle_path).map_err(error::GarbageCollectorMode::InitIO)?;
    let mut gc_percent_file =
        File::create(gc_percent_path).map_err(error::GarbageCollectorMode::InitIO)?;

    let mut max_pause_file =
        File::create(max_pause_path).map_err(error::GarbageCollectorMode::InitIO)?;
    let mut heap_peak_file =
        File::create(heap_peak_path).map_err(error::GarbageCollectorMode::InitIO)?;
    let mut peak_workset_file =
        File::create(peak_workset_path).map_err(error::GarbageCollectorMode::InitIO)?;
    let mut gc_rounds_file =
        File::create(gc_rounds_path).map_err(error::GarbageCollectorMode::InitIO)?;

    let mut vec: Vec<(&str, &LazyLock<Program>)> = progs.into_iter().collect();
    vec.sort_by_key(|(n, _)| *n);
    let (names, benchmarks): (Vec<&str>, Vec<&LazyLock<Program>>) = vec.into_iter().unzip();
    let results: Vec<_> = benchmarks
        .par_iter()
        .zip(names.par_iter())
        .progress_count(benchmarks.len() as u64)
        .map(|(p, name)| {
            // run a test to get gc free runtime and an approximate peak work set size
            simulate(name, p, 0, BIG_HEAP, GC_AT)
                .map_err(error::GarbageCollectorMode::Simulation)
                .and_then(|(c, _)| {
                    let peak_workset = c.get_stat().peak_workset_size;
                    // run several more rounds with different heap size
                    let points = if peak_workset > 1000 {
                        vec![2.5, 4.0, 5.0, 6.0]
                    } else {
                        vec![2.5, 5.0, 10.0, 20.0]
                    };
                    points
                        .into_iter()
                        .map(|pt| {
                            // println!(
                            //     "PEAK: {}; HEAP SIZE: {}",
                            //     peak_workset,
                            //     (peak_workset as f32 * pt) as usize
                            // );
                            simulate(name, p, DLV_GC, (peak_workset as f32 * pt) as usize, GC_AT)
                                .map_err(error::GarbageCollectorMode::Simulation)
                        })
                        .collect::<Result<Vec<(OurosCore, u32)>, error::GarbageCollectorMode>>()
                        .map(|res| {
                            let res_cycle: Vec<u32> =
                                res.iter().map(|(_, cycles)| *cycles).collect();
                            let res_gc_percent: Vec<f32> = res
                                .iter()
                                .map(|(c, time)| {
                                    let stat = c.get_stat();
                                    let gc_overhead = max(
                                        stat.dheap_stat.gc_stall_cycles,
                                        stat.reducer_stat.gc_stall_cycles,
                                    );
                                    percent_of(gc_overhead, *time)
                                })
                                .collect();
                            let res_max_pause: Vec<u32> = res
                                .iter()
                                .map(|(core, _)| {
                                    max(
                                        core.get_stat().reducer_stat.gc_longest_stall,
                                        core.get_stat().dheap_stat.gc_longest_stall,
                                    )
                                })
                                .collect();
                            let res_gc_rounds: Vec<u32> = res
                                .iter()
                                .map(|(c, _)| c.get_stat().gc_stat.gc_rounds)
                                .collect();
                            let res_points: Vec<f32> = res
                                .iter()
                                .map(|(core, _)| {
                                    core.heap_size as f32
                                        / (core.get_stat().peak_workset_size as f32)
                                })
                                .collect();
                            (
                                res_cycle,
                                res_gc_percent,
                                res_max_pause,
                                res_points,
                                peak_workset,
                                res_gc_rounds,
                            )
                        })
                })
        })
        .collect::<Result<_, error::GarbageCollectorMode>>()?;

    for ((cycle, percent, max_pause, points, peak, rounds), n) in results.into_iter().zip(names) {
        println!(
            "{:<10} | Peak work set {} | GC rounds {:?} | GC% {:?} | Max pause {:?} | Heap size / Peak work set {:?}",
            n, peak, rounds, percent, max_pause, points
        );
        writeln!(cycle_file, "{},{}", n, vec_to_string(&cycle))
            .map_err(error::GarbageCollectorMode::OutputIO)?;
        writeln!(gc_percent_file, "{},{}", n, vec_to_string(&percent))
            .map_err(error::GarbageCollectorMode::OutputIO)?;
        writeln!(max_pause_file, "{},{}", n, vec_to_string(&max_pause))
            .map_err(error::GarbageCollectorMode::OutputIO)?;
        writeln!(heap_peak_file, "{},{}", n, vec_to_string(&points))
            .map_err(error::GarbageCollectorMode::OutputIO)?;
        writeln!(gc_rounds_file, "{},{}", n, vec_to_string(&rounds))
            .map_err(error::GarbageCollectorMode::OutputIO)?;
        writeln!(peak_workset_file, "{},{}", n, peak)
            .map_err(error::GarbageCollectorMode::OutputIO)?;
    }

    Ok(())
}

const NUMBER_ACTIVE_THREADS: usize = 4;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
#[command(next_line_help = true)]
struct Args {
    #[arg(short, long)]
    mode: Option<Mode>,

    #[arg(short, long)]
    prog_name: Option<String>,

    #[arg(short, long, default_value_t = NUMBER_ACTIVE_THREADS)]
    num_threads: usize,
}

#[derive(ValueEnum, Clone, Debug, Default)]
enum Mode {
    #[default]
    All,
    Gc,
    /// Run a 2x2 FISH smoke test, defaulting to the compiled FIBPAR image.
    FishTest,
}

// FIX: move rest of code above into lib.rs
// FIX: add thisError or anyhow
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() {
    match run() {
        Ok(()) => (),
        Err(e) => {
            error::report_ouros(e);
        }
    }
}

fn run() -> Result<(), error::Ouros> {
    let _tracy = tracy_client::Client::start();

    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    println!("examples of command to run:");
    println!("cargo run -- --mode=all");
    println!("cargo run -- --prog-name=FIB");
    println!("cargo run -- --mode=fish-test");

    let ref parsed_args @ Args { num_threads, .. } = Args::parse();

    rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .start_handler(|idx| {
            if let Some(client) = tracy_client::Client::running() {
                client.set_thread_name(&format!("rayon-worker-{idx}"));
            }
        })
        .build_global()
        .map_err(error::Initialisation::from)
        .map_err(error::Ouros::from)
        .and({
            let progs = benchmarks!(
                // ADJOXO, BRAUN, CLAUSIFY, COUNTDOWN, FIB, MSS, ORDLIST, PERMSORT, QUEENS, QUEENS2,
                // SKIABSEVAL, SUMEULER, SUMPUZ, TAUT, TREEPARI, /*TREESUM,*/ TRIBELIE, WHILEX,
                ADJOXO, BRAUN, CLAUSIFY, COUNTDOWN, FIB, MSS, QUEENS, QUEENS2, SUMEULER, WHILEX,
            ); // ignoring TREESUM as it does not have much garbage..

            match parsed_args {
                Args {
                    mode: Some(Mode::FishTest),
                    prog_name,
                    ..
                } => {
                    let name = prog_name.as_deref().unwrap_or("FIBPAR");
                    let prog = if name == "FIBPAR" {
                        &FIBPAR
                    } else {
                        *progs
                            .get(name)
                            .ok_or_else(|| error::Initialisation::ProgramNotFound {
                                program_name: name.to_string(),
                            })
                            .map_err(error::Ouros::from)?
                    };
                    run_fish_test(name, prog).map_err(error::Ouros::SimulationMode)
                }
                Args {
                    prog_name: Some(program_name),
                    ..
                } => {
                    println!("running {}", program_name);
                    // for now the mode will be ignored if a specific program is select
                    // can have an extra check in the future to make it correct
                    run_big_prog(
                        program_name,
                        progs
                            .get(program_name.as_str())
                            .ok_or(error::Initialisation::ProgramNotFound {
                                program_name: program_name.to_string(),
                            })
                            .map_err(error::Ouros::from)?,
                    )
                    .map_err(error::Ouros::SimulationMode)
                }
                Args {
                    mode: Some(Mode::All),
                    ..
                } => run_benchmarks(progs, false).map_err(error::Ouros::BenchmarkingMode),
                Args {
                    mode: Some(Mode::Gc),
                    ..
                } => eval_gc(progs).map_err(error::Ouros::GarbageCollectorMode),
                Args {
                    mode: None,
                    prog_name: None,
                    ..
                } => Err(error::Initialisation::InvalidCliArgs {
                    reason: "need to select a mode or a specific program name to run".to_string(),
                })
                .map_err(error::Ouros::from),
            }
        })
}
