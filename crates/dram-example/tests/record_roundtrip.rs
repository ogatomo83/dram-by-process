//! 記録側の要 — アロケータ内から記録しても再帰・デッドロックしないこと、
//! そして書いたものがそのまま読み戻せることを確かめる。

use dram_core::{Event, TraceReader};

#[global_allocator]
static ALLOC: dram::Alloc = dram::Alloc::system();

#[dram::trace(vars)]
fn work() -> usize {
    let mut v: Vec<String> = Vec::new();
    for i in 0..32 {
        v.push(format!("{i}"));
    }
    v.len()
}

#[test]
fn records_heap_and_stack_without_reentrancy() {
    let path = std::env::temp_dir().join("dram-record-roundtrip.dram");
    let session = dram::init(&path).unwrap();
    dram::mark!("work");
    let n = work();
    session.finish().unwrap();
    assert_eq!(n, 32);

    let trace = TraceReader::read(&path).unwrap();

    let allocs = trace.records.iter().filter(|r| matches!(r.event, Event::Alloc { .. })).count();
    let enters: Vec<_> = trace
        .records
        .iter()
        .filter_map(|r| match r.event {
            Event::Enter { func, .. } => Some(trace.strings.resolve(func)),
            _ => None,
        })
        .collect();
    let vars: Vec<_> = trace
        .records
        .iter()
        .filter_map(|r| match r.event {
            Event::VarBirth { name, .. } => Some(trace.strings.resolve(name)),
            _ => None,
        })
        .collect();

    assert!(allocs >= 32, "expected at least one alloc per pushed String, got {allocs}");
    assert!(enters.contains(&"record_roundtrip::work"), "got {enters:?}");
    assert!(vars.contains(&"v"), "#[trace(vars)] should register `v`, got {vars:?}");

    // Enter と Leave は釣り合い、途中でマイナスに沈まないこと。
    let mut depth = 0i32;
    for r in &trace.records {
        match r.event {
            Event::Enter { .. } => depth += 1,
            Event::Leave { .. } => depth -= 1,
            _ => {}
        }
        assert!(depth >= 0, "stack depth went negative at tick {}", r.tick);
    }
    assert_eq!(depth, 0, "unbalanced Enter/Leave");
}
