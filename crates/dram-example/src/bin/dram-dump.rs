//! 記録した `.dram` を人間可読に出す。ビューアができるまでの確認用であり、
//! 同時に「イベント列だけで状態を再構築できる」ことの検証でもある。

use dram_core::{Event, Region, TraceReader};
use std::collections::BTreeMap;

fn main() -> std::io::Result<()> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "trace.dram".to_string());
    let trace = TraceReader::read(&path)?;

    let verbose = std::env::args().any(|a| a == "-v");

    // イベント列だけからスタックとヒープの状態を再構築する。
    // ビューアが各時刻で行うのと同じことを、ここでは最終時刻まで一気に進めている。
    let mut depth: BTreeMap<u32, usize> = BTreeMap::new();
    let mut live: BTreeMap<u64, u64> = BTreeMap::new();
    let mut peak_bytes = 0u64;
    let mut live_bytes = 0u64;
    let mut max_depth = 0usize;
    let (mut allocs, mut deallocs, mut reallocs) = (0u64, 0u64, 0u64);

    for rec in &trace.records {
        let d = depth.entry(rec.tid).or_default();
        match rec.event {
            Event::Alloc { addr, size, .. } => {
                allocs += 1;
                live.insert(addr, size);
                live_bytes += size;
            }
            Event::Dealloc { addr, .. } => {
                deallocs += 1;
                if let Some(size) = live.remove(&addr) {
                    live_bytes -= size;
                }
            }
            Event::Realloc { old_addr, new_addr, new_size, .. } => {
                reallocs += 1;
                if let Some(size) = live.remove(&old_addr) {
                    live_bytes -= size;
                }
                live.insert(new_addr, new_size);
                live_bytes += new_size;
            }
            Event::Enter { .. } => {
                *d += 1;
                max_depth = max_depth.max(*d);
            }
            Event::Leave { .. } => *d = d.saturating_sub(1),
            _ => {}
        }
        peak_bytes = peak_bytes.max(live_bytes);

        if verbose {
            let indent = "  ".repeat(*d);
            let label = match rec.event {
                Event::Enter { func, sp } => format!("→ {} (sp={sp:#x})", trace.strings.resolve(func)),
                Event::Leave { func, .. } => format!("← {}", trace.strings.resolve(func)),
                Event::Alloc { addr, size, .. } => format!("alloc {size:>6} B @ {addr:#x}"),
                Event::Dealloc { addr, size } => format!("free  {size:>6} B @ {addr:#x}"),
                Event::Realloc { old_addr, new_addr, old_size, new_size, .. } => {
                    let moved = if old_addr == new_addr { "in-place" } else { "moved" };
                    format!("realloc {old_size} → {new_size} B @ {old_addr:#x} → {new_addr:#x} ({moved})")
                }
                Event::VarBirth { name, addr, size } => {
                    format!("var  {} : {size} B @ {addr:#x}", trace.strings.resolve(name))
                }
                Event::VarDeath { addr } => format!("var† @ {addr:#x}"),
                Event::StackDelta { base, span, sp, blob } => format!(
                    "stack δ {:>5} B of {span} B  [{:#x}..{base:#x}) sp={sp:#x}",
                    trace.blob(blob).len(),
                    base - span as u64
                ),
                Event::BlockData { addr, len, blob } => {
                    format!("bytes {len:>6} B @ {addr:#x} ({} B blob)", trace.blob(blob).len())
                }
                Event::Mark { label } => format!("── {} ──", trace.strings.resolve(label)),
            };
            let region = match rec.event.region() {
                Region::Heap => "heap ",
                Region::Stack => "stack",
                Region::Meta => "     ",
            };
            println!("{:>8} {:>10}µs t{} {region} {indent}{label}", rec.tick, rec.wall_ns / 1000, rec.tid);
        }
    }

    println!("--- {path} ---");
    println!("events        : {}", trace.records.len());
    println!("  alloc       : {allocs}");
    println!("  dealloc     : {deallocs}");
    println!("  realloc     : {reallocs}");
    println!("interned names: {}", trace.strings.len());
    println!("blobs         : {} ({} B)", trace.blobs.len(), trace.blob_bytes());
    println!("max stack depth: {max_depth}");
    println!("peak live heap : {peak_bytes} B");
    println!("leaked at end  : {live_bytes} B in {} blocks", live.len());
    Ok(())
}
