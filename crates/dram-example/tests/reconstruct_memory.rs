//! パイプライン全体の証明。
//!
//! 既知の値をスタックとヒープに置いて記録し、トレースだけから
//! 「その番地にそのバイト列が入っていた」ことを復元できるかを見る。
//! ここが通れば、ビューアは復元済みの状態を描くだけでよい。

use dram_core::{Event, Replay, TraceReader, settled_index};

#[global_allocator]
static ALLOC: dram::Alloc = dram::Alloc::system();

const SECRET: u64 = 0x0123_4567_89AB_CDEF;

/// 記録器はプロセスに 1 つしかないので、記録するテストは直列に走らせる。
/// (これを忘れると `dram::init` が AlreadyExists を返す)
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[dram::trace(vars)]
fn holds_a_secret() -> u64 {
    let secret: u64 = SECRET;
    let heaped: Vec<u64> = vec![SECRET; 4];
    dram::mark!("secret-is-live");
    std::hint::black_box(&heaped);
    std::hint::black_box(secret)
}

/// `holds_a_secret` と**同じ深さ**で呼ぶ関数。フレームが同じ領域を再利用するので、
/// 幽霊を踏み潰す側になる。
#[dram::trace(vars)]
fn stomps_the_ghost() {
    let filler: [u64; 8] = [0xFFFF_FFFF_FFFF_FFFF; 8];
    std::hint::black_box(&filler);
}

#[test]
fn reconstructs_stack_and_heap_bytes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let path = std::env::temp_dir().join("dram-reconstruct.dram");
    let session = dram::init(&path).unwrap();
    holds_a_secret();
    // 呼び出し元の深さから覗く。ここの sp は secret の番地より**上**なので、
    // secret のあたりは「もう生きていないが、最後に見えた姿のまま残る」。
    dram::mark!("secret-is-gone");
    stomps_the_ghost();
    dram::mark!("ghost-is-stomped");
    session.finish().unwrap();

    let trace = TraceReader::read(&path).unwrap();
    let replay = Replay::build(&trace, 64);

    // `secret` の番地を VarBirth から拾う。
    let secret_addr = trace
        .records
        .iter()
        .find_map(|r| match r.event {
            Event::VarBirth { name, addr, size } if trace.strings.resolve(name) == "secret" => {
                assert_eq!(size, 8);
                Some(addr)
            }
            _ => None,
        })
        .expect("no VarBirth for `secret`");

    // 撮影結果はイベントの後に出るので、そこまで含めた位置で状態を見る。
    let at_mark = |label: &str| {
        let i = trace
            .records
            .iter()
            .position(|r| {
                matches!(r.event, Event::Mark { label: l } if trace.strings.resolve(l) == label)
            })
            .unwrap_or_else(|| panic!("mark {label} not found"));
        settled_index(&trace, i)
    };

    // ---- 生存中: スタック上に値が読めること ----
    let live = replay.state_after(&trace, at_mark("secret-is-live"));
    let t = live.threads.values().next().expect("no thread state");
    let i = t.stack.index_of(secret_addr).expect("secret is outside the captured window");
    let got = u64::from_le_bytes(t.stack.bytes[i..i + 8].try_into().unwrap());
    assert_eq!(got, SECRET, "stack bytes did not round-trip");
    assert!(t.stack.is_live(secret_addr), "secret should be inside the live frames");

    // ---- ヒープ: vec![SECRET; 4] の中身が読めること ----
    let block = live
        .heap
        .values()
        .find(|b| b.freed.is_none() && b.bytes.len() == 32)
        .expect("no live 32-byte block");
    for (n, chunk) in block.bytes.chunks_exact(8).enumerate() {
        assert_eq!(
            u64::from_le_bytes(chunk.try_into().unwrap()),
            SECRET,
            "heap element {n} did not round-trip"
        );
    }

    // ---- 死んだ直後: 番地は「生きていない」が、バイトはまだ残っている ----
    let gone = replay.state_after(&trace, at_mark("secret-is-gone"));
    let t = gone.threads.values().next().unwrap();
    assert!(
        !t.stack.is_live(secret_addr),
        "secret's frame has been left; the address must no longer count as live"
    );

    let i = t.stack.index_of(secret_addr).unwrap();
    let ghost = u64::from_le_bytes(t.stack.bytes[i..i + 8].try_into().unwrap());
    assert_eq!(
        ghost, SECRET,
        "the popped frame's bytes should still be visible as a ghost — \
         this is the whole point of the stack view"
    );

    // ---- そして次の呼び出しに踏み潰される ----
    //
    // 兄弟呼び出しは同じ深さ = 同じスタック領域を使うので、幽霊は長くは残らない。
    // 「入って、消えて、上書きされる」の最後の一歩がこれ。
    let stomped = replay.state_after(&trace, at_mark("ghost-is-stomped"));
    let t = stomped.threads.values().next().unwrap();
    let i = t.stack.index_of(secret_addr).unwrap();
    let after = u64::from_le_bytes(t.stack.bytes[i..i + 8].try_into().unwrap());
    assert_ne!(after, SECRET, "a sibling call at the same depth should have overwritten the ghost");
}

/// キーフレームから飛んでも、先頭から順に適用したのと同じ状態になること。
#[test]
fn seeking_matches_sequential_replay() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let path = std::env::temp_dir().join("dram-seek.dram");
    let session = dram::init(&path).unwrap();
    holds_a_secret();
    stomps_the_ghost();
    session.finish().unwrap();

    let trace = TraceReader::read(&path).unwrap();
    let coarse = Replay::build(&trace, 512);
    let fine = Replay::build(&trace, 1);
    assert!(coarse.keyframe_count() < fine.keyframe_count());

    for n in [0, 1, trace.records.len() / 3, trace.records.len()] {
        let a = coarse.state_after(&trace, n);
        let b = fine.state_after(&trace, n);
        assert_eq!(a.tick, b.tick, "tick diverged at n={n}");
        assert_eq!(a.live_heap_bytes(), b.live_heap_bytes(), "live heap diverged at n={n}");
        for (tid, ta) in &a.threads {
            let tb = &b.threads[tid];
            assert_eq!(ta.stack.bytes, tb.stack.bytes, "stack bytes diverged at n={n}");
            assert_eq!(ta.frames.len(), tb.frames.len(), "frame depth diverged at n={n}");
        }
    }
}
