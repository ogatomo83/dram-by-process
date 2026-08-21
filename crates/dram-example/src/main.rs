//! 記録対象のサンプル。ヒープとスタックが絡む動きを意図的に作ってある。

use std::io;

#[global_allocator]
static ALLOC: dram::Alloc = dram::Alloc::system();

/// 再帰でスタックが深く積まれ、その間にヒープ側は memo が伸びていく。
#[dram::trace(vars)]
fn fib(n: u32, memo: &mut Vec<Option<u64>>) -> u64 {
    if let Some(hit) = memo[n as usize] {
        return hit;
    }
    let value = if n < 2 { n as u64 } else { fib(n - 1, memo) + fib(n - 2, memo) };
    memo[n as usize] = Some(value);
    value
}

/// 何度も再確保が起きる。Realloc がアドレス移動を伴う様子が見える。
#[dram::trace(vars)]
fn grow_and_drop() {
    let mut buf: Vec<u64> = Vec::new();
    for i in 0..64 {
        buf.push(i);
    }
    let doubled: Vec<u64> = buf.iter().map(|x| x * 2).collect();
    drop(buf);
    let _joined = doubled.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
}

/// 短命な確保が連続する。ヒープ上で同じアドレスが再利用される様子が見える。
#[dram::trace(vars)]
fn churn() {
    for i in 0..16u32 {
        let tmp = format!("item-{i:03}");
        let scratch = vec![i; 8];
        std::hint::black_box((&tmp, &scratch));
    }
}

fn main() -> io::Result<()> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "trace.dram".to_string());
    let session = dram::init(&path)?;

    dram::mark!("fib");
    let mut memo = vec![None; 25];
    let answer = fib(24, &mut memo);

    dram::mark!("grow_and_drop");
    grow_and_drop();

    dram::mark!("churn");
    churn();

    dram::mark!("done");
    let dropped = dram::dropped_events();
    session.finish()?;

    println!("fib(24) = {answer}");
    println!("wrote {path} (pre-main で取りこぼしたイベント: {dropped})");
    Ok(())
}
