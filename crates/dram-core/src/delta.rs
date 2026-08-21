//! 16 バイト単位のチャンク差分。
//!
//! スタックは 1 イベントあたり数十バイトしか変わらないのに、領域そのものは数 KB ある。
//! 毎回まるごと送ると量が跳ねるので、変わったチャンクだけを送る。
//!
//! blob の中身:
//!
//! ```text
//! repeated: [u32 offset][u32 len][len bytes]
//! ```
//!
//! `offset` は領域先頭からの相対位置。連続して変わったチャンクは 1 つの run に畳む。

pub const CHUNK: usize = 16;

/// `prev` を `cur` にするための差分を `out` に書き、`prev` を `cur` の内容に更新する。
///
/// 長さが違う場合は `cur` 全体を 1 つの run として出す (領域が伸縮したとき)。
pub fn encode(prev: &mut Vec<u8>, cur: &[u8], out: &mut Vec<u8>) {
    if prev.len() != cur.len() {
        out.clear();
        prev.clear();
        prev.extend_from_slice(cur);
        push_run(out, 0, cur);
        return;
    }
    encode_at(prev, 0, cur, out);
}

/// 固定長の影バッファの一部分だけを差し替える版。
///
/// スタックは深さによって「今見えている範囲」が伸び縮みするが、影バッファ自体は
/// 固定長のまま `[base - N, base)` に貼り付けておきたい。長さの違いを伸縮として
/// 扱うと深さが変わるたびに全体を再送してしまうので、範囲を `offset` で指定する。
///
/// `out` に載る offset は**影バッファ先頭からの絶対位置**。
pub fn encode_at(prev: &mut [u8], offset: usize, cur: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let prev = &mut prev[offset..offset + cur.len()];

    let mut i = 0;
    while i < cur.len() {
        let end = (i + CHUNK).min(cur.len());
        if cur[i..end] == prev[i..end] {
            i = end;
            continue;
        }
        // 変化の始まり。連続して変わっているチャンクをまとめて 1 run にする。
        let run_start = i;
        let mut run_end = end;
        while run_end < cur.len() {
            let next_end = (run_end + CHUNK).min(cur.len());
            if cur[run_end..next_end] == prev[run_end..next_end] {
                break;
            }
            run_end = next_end;
        }
        push_run(out, (offset + run_start) as u32, &cur[run_start..run_end]);
        prev[run_start..run_end].copy_from_slice(&cur[run_start..run_end]);
        i = run_end;
    }
}

fn push_run(out: &mut Vec<u8>, offset: u32, bytes: &[u8]) {
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// `encode` が作った差分を `buf` に適用する。
///
/// `target_len` は適用後の領域長。**領域が縮んだときに古い末尾が残らないよう、
/// 差分の適用前に必ずこの長さへ合わせる。** 長さを差分自身に埋め込まないのは、
/// 変化なしの差分を本当に 0 バイトに保つため (呼び出し側は `span` / `len` として
/// 常に長さを知っている)。
///
/// 壊れた差分は `false` を返し、それまでに適用した分は残す
/// (途中で切れたトレースでも読めるところまで見せたい)。
pub fn apply(buf: &mut Vec<u8>, blob: &[u8], target_len: usize) -> bool {
    buf.resize(target_len, 0);
    let mut p = 0usize;
    while p < blob.len() {
        if p + 8 > blob.len() {
            return false;
        }
        let offset = u32::from_le_bytes(blob[p..p + 4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(blob[p + 4..p + 8].try_into().unwrap()) as usize;
        p += 8;
        if p + len > blob.len() {
            return false;
        }
        if buf.len() < offset + len {
            buf.resize(offset + len, 0);
        }
        buf[offset..offset + len].copy_from_slice(&blob[p..p + len]);
        p += len;
    }
    true
}

/// 内容ハッシュ (FNV-1a 64)。
///
/// ヒープブロックは前回の内容を保持せずハッシュだけ持ち、変化したものだけ送る。
/// ブロック数ぶんの複製を抱えずに済むのが狙い。
pub fn hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(frames: &[Vec<u8>]) {
        let mut enc_prev = Vec::new();
        let mut dec = Vec::new();
        let mut blob = Vec::new();
        for f in frames {
            encode(&mut enc_prev, f, &mut blob);
            assert!(apply(&mut dec, &blob, f.len()), "malformed delta");
            assert_eq!(&dec, f, "decoded state diverged");
            assert_eq!(&enc_prev, f, "encoder's shadow copy diverged");
        }
    }

    #[test]
    fn tracks_a_sequence_of_edits() {
        let mut a = vec![0u8; 64];
        let b = {
            let mut b = a.clone();
            b[3] = 9; // 先頭チャンク
            b[40] = 7; // 離れたチャンク
            b
        };
        let c = {
            let mut c = b.clone();
            c[17..48].fill(0xaa); // 連続した複数チャンク
            c
        };
        a[0] = 1;
        roundtrip(&[a, b, c]);
    }

    #[test]
    fn resize_resends_everything() {
        roundtrip(&[vec![1u8; 32], vec![2u8; 80], vec![3u8; 16]]);
    }

    /// スタックの深さが変わっても、影バッファは固定長のまま差分は小さく保たれること。
    /// ここが崩れると毎イベント領域全体を再送してトレースが肥大する。
    #[test]
    fn growing_window_only_sends_the_new_part() {
        const N: usize = 256;
        let mut prev = vec![0u8; N];
        let mut out = Vec::new();

        // 浅いフレーム: 末尾 64 バイトだけが見えている
        let shallow = vec![0xaa; 64];
        encode_at(&mut prev, N - 64, &shallow, &mut out);
        assert_eq!(out.len(), 64 + 8, "first sight of the window sends it whole");

        // 深くなった: 見える範囲が 128 バイトに。既出の 64 バイトは変わっていない
        let mut deep = vec![0xbb; 128];
        deep[64..].copy_from_slice(&shallow);
        encode_at(&mut prev, N - 128, &deep, &mut out);
        assert_eq!(out.len(), 64 + 8, "only the newly exposed half should be sent");

        // 同じ状態をもう一度撮っても何も出ない
        encode_at(&mut prev, N - 128, &deep, &mut out);
        assert!(out.is_empty());

        // 復元できること
        let mut dec = Vec::new();
        let mut prev2 = vec![0u8; N];
        let mut blob = Vec::new();
        encode_at(&mut prev2, N - 64, &shallow, &mut blob);
        assert!(apply(&mut dec, &blob, N));
        encode_at(&mut prev2, N - 128, &deep, &mut blob);
        assert!(apply(&mut dec, &blob, N));
        assert_eq!(&dec[N - 128..], &deep[..]);
    }

    #[test]
    fn unchanged_frame_costs_nothing() {
        let frame = vec![5u8; 128];
        let mut prev = Vec::new();
        let mut blob = Vec::new();
        encode(&mut prev, &frame, &mut blob);
        assert!(!blob.is_empty());
        encode(&mut prev, &frame, &mut blob);
        assert!(blob.is_empty(), "identical frame should produce an empty delta");
    }
}
