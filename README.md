# dram

Rust プログラムのヒープとスタックの動きを記録し、あとからアニメーションとして再生する。

## 構成

| クレート | 役割 |
|---|---|
| `dram-core` | イベントスキーマと `.dram` ファイル形式。記録側とビューア側の唯一の契約 |
| `dram-record` | 記録側。計装アロケータとフレーム計装 |
| `dram-macros` | `#[dram::trace]` |
| `dram` | 上記3つのファサード。利用者はこれだけを依存に足す |
| `dram-example` | サンプル記録対象 + `dram-dump` CLI |

`dram-viewer` (egui) は未着手。

## 使い方

```rust
#[global_allocator]
static ALLOC: dram::Alloc = dram::Alloc::system();

#[dram::trace(vars)]
fn build() -> Vec<u32> {
    let mut v = Vec::new();
    v.extend(0..100);
    v
}

fn main() -> std::io::Result<()> {
    let session = dram::init("trace.dram")?;
    build();
    session.finish()
}
```

```
cargo run --bin dram-example -- trace.dram
cargo run --bin dram-dump   -- trace.dram -v
```

## 設計上の決めごと

**アロケータ内からの記録は再入する。** `GlobalAlloc::alloc` の中で記録コードが確保を
行うと無限再帰する。二段構えで塞いでいる:

1. `const { Cell::new(false) }` で初期化し `Drop` を持たない TLS の再入ガード。
   この形なら遅延初期化も TLS デストラクタ登録も起きず、ガード自体が確保を誘発しない。
   `RefCell<Vec<_>>` などにすると初回アクセスで確保が走り、その場で再帰する。
2. 書き出し経路をアロケーションフリーに保つ。レコードはスタック上の固定配列に
   postcard でエンコードし、容量固定の `BufWriter` に length-prefix で流す。

**シャドウコールスタックは持たない。** `Enter` / `Leave` を素直に記録すれば、
呼び出しスタックはビューア側で再構築できる。おかげで確保ごとのバックトレース取得
(1 回あたり µs 級 + 確保を伴う) を完全に回避できる。

**時刻は 2 本立て。** `tick` はグローバル単調カウンタでスレッド跨ぎの全順序を与える。
`wall_ns` は再生ペース専用で、スレッド間では逆転しうる。順序付けに使ってはいけない。

**`Dealloc` は解放の前に記録する。** 後に回すと、他スレッドが同じアドレスを再確保して
`Alloc` を記録した後にこちらの `Dealloc` が届き、アドレス再利用が逆転して見える。

**文字列は末尾のテーブルに。** レコードを固定小サイズに保つため関数名は ID に潰し、
表は記録終了時にファイル末尾へ追記、フッタにそのオフセットを置く。

**最適化ではスタックに値が現れない。** リリースビルドではローカル変数がレジスタに
留まりメモリに一度も出ないことがある。ワークスペースの `[profile.dev]` は
`opt-level = 0` / `debug = 2` を明示している。なお `#[trace(vars)]` が生成する
`&x` は、その変数をアドレス可能にする副作用を持つ。

## 制限

- `dram::init` より前 (std ランタイム初期化など) の確保は記録されない。件数のみ
  `dram::dropped_events()` に残る。
- `#[trace(vars)]` が拾うのは本体直下の単純な `let x = ...;` のみ。それ以外は
  `dram::watch!(x)` で手動登録する。
- `Session` を drop せずにプロセスが終わるとトレースは読めない (末尾マジックが無いため、
  リーダーは黙って壊れた値を返さずエラーにする)。

## この先

- P1: `dram-viewer` (egui) — タイムラインスクラバ、スタックのフレーム積み上げ、
  ヒープのブロックマップ。逆再生を軽くするため N イベントごとのキーフレーム。
- P2: 値そのものの記録 (`VarWrite`)。
- P3: 記録バックエンドの差し替え (Frida / LLDB で再ビルド不要の対象へ)。
  `dram-core` のスキーマは据え置ける。

## ライセンス

MIT または Apache-2.0 のデュアルライセンス。好きな方を選んで使ってください。

- [LICENSE-MIT](LICENSE-MIT)
- [LICENSE-APACHE](LICENSE-APACHE)
