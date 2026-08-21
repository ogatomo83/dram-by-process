//! `.dram` トレースファイル形式。
//!
//! ```text
//! "DRAMTRC\0"  u32 version
//! [ u8 tag | u32 len | payload ] *      <- 記録中にストリームで追記
//! postcard(StringTable)                  <- 終了時に追記
//! u64 string_table_offset
//! "DRAMEND\0"
//! ```
//!
//! tag は 2 種類:
//!
//! - `0` = `postcard(Record)`
//! - `1` = blob (メモリ内容の生バイト)。出現順に [`BlobId`] が振られる。
//!
//! blob を別枠にしているのは、`Record` を固定小サイズに保ったままメモリ内容を
//! 運ぶため。blob は**それを参照する Record の直前**に書く決まりにしてあるので、
//! 読み手は前方参照を解決する必要がない。
//!
//! 文字列表を末尾に置くのは、記録中は表がまだ確定しないから。読む側は末尾から
//! オフセットを引いて表を先に読み、その後で本体を復号する。

use crate::{Record, StringTable};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// blob の識別子。トレース内での出現順。
pub type BlobId = u32;

const MAGIC: &[u8; 8] = b"DRAMTRC\0";
const END_MAGIC: &[u8; 8] = b"DRAMEND\0";
const VERSION: u32 = 2;
const HEADER_LEN: u64 = 12;
const FOOTER_LEN: u64 = 8 + 8; // offset + end magic

const TAG_RECORD: u8 = 0;
const TAG_BLOB: u8 = 1;

/// 1 レコードの postcard 表現の上限。全フィールドが varint 最大長になっても収まる。
const MAX_RECORD: usize = 128;

pub struct TraceWriter {
    out: BufWriter<File>,
    written: u64,
    next_blob: BlobId,
}

impl TraceWriter {
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        out.write_all(MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        Ok(Self { out, written: 0, next_blob: 0 })
    }

    /// レコードを 1 件追記する。
    ///
    /// **この関数はヒープを一切触らない。** `GlobalAlloc` の内側から呼ばれるため、
    /// エンコード先はスタック上の固定配列、書き出し先は容量固定の `BufWriter` に限る。
    pub fn write_record(&mut self, rec: &Record) -> io::Result<()> {
        let mut buf = [0u8; MAX_RECORD];
        let encoded = postcard::to_slice(rec, &mut buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.frame(TAG_RECORD, encoded)?;
        self.written += 1;
        Ok(())
    }

    /// メモリ内容を追記し、その [`BlobId`] を返す。
    ///
    /// 返った id を参照する `Record` を、**この直後に**書くこと。
    /// blob はアロケータ経路からは書かれないので、こちらは確保を気にしなくてよい。
    pub fn write_blob(&mut self, bytes: &[u8]) -> io::Result<BlobId> {
        self.frame(TAG_BLOB, bytes)?;
        let id = self.next_blob;
        self.next_blob += 1;
        Ok(id)
    }

    fn frame(&mut self, tag: u8, payload: &[u8]) -> io::Result<()> {
        self.out.write_all(&[tag])?;
        self.out.write_all(&(payload.len() as u32).to_le_bytes())?;
        self.out.write_all(payload)
    }

    pub fn records_written(&self) -> u64 {
        self.written
    }

    pub fn blobs_written(&self) -> u64 {
        self.next_blob as u64
    }

    /// 文字列表とフッタを書いてファイルを閉じる。これを呼ばないとトレースは読めない。
    pub fn finish(mut self, strings: &StringTable) -> io::Result<()> {
        self.out.flush()?;
        let offset = self.out.get_ref().stream_position()?;
        let table = postcard::to_stdvec(strings)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.out.write_all(&table)?;
        self.out.write_all(&offset.to_le_bytes())?;
        self.out.write_all(END_MAGIC)?;
        self.out.flush()?;
        Ok(())
    }
}

/// 読み込み済みトレース一式。
pub struct Trace {
    pub records: Vec<Record>,
    /// [`BlobId`] で引くメモリ内容。
    pub blobs: Vec<Vec<u8>>,
    pub strings: StringTable,
}

impl Trace {
    pub fn blob(&self, id: BlobId) -> &[u8] {
        self.blobs.get(id as usize).map(Vec::as_slice).unwrap_or(&[])
    }

    /// blob が占めるバイト数。トレースの重さはほぼこれで決まる。
    pub fn blob_bytes(&self) -> usize {
        self.blobs.iter().map(Vec::len).sum()
    }
}

pub struct TraceReader;

impl TraceReader {
    pub fn read(path: impl AsRef<Path>) -> io::Result<Trace> {
        let mut f = File::open(path)?;
        let total = f.seek(SeekFrom::End(0))?;
        if total < HEADER_LEN + FOOTER_LEN {
            return Err(bad("file too short to be a .dram trace"));
        }

        // フッタ: 文字列表の位置と終端マジック
        f.seek(SeekFrom::End(-(FOOTER_LEN as i64)))?;
        let mut footer = [0u8; FOOTER_LEN as usize];
        f.read_exact(&mut footer)?;
        if &footer[8..16] != END_MAGIC {
            return Err(bad("missing end magic: trace was not finished (call TraceWriter::finish)"));
        }
        let table_offset = u64::from_le_bytes(footer[0..8].try_into().unwrap());
        let table_end = total - FOOTER_LEN;
        if table_offset < HEADER_LEN || table_offset > table_end {
            return Err(bad("string table offset out of range"));
        }

        // ヘッダ
        f.seek(SeekFrom::Start(0))?;
        let mut header = [0u8; HEADER_LEN as usize];
        f.read_exact(&mut header)?;
        if &header[0..8] != MAGIC {
            return Err(bad("not a .dram trace"));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(bad(&format!("unsupported .dram version {version} (expected {VERSION})")));
        }

        // 文字列表
        let mut table_bytes = vec![0u8; (table_end - table_offset) as usize];
        f.seek(SeekFrom::Start(table_offset))?;
        f.read_exact(&mut table_bytes)?;
        let strings: StringTable =
            postcard::from_bytes(&table_bytes).map_err(|e| bad(&e.to_string()))?;

        // 本体
        let mut body = vec![0u8; (table_offset - HEADER_LEN) as usize];
        f.seek(SeekFrom::Start(HEADER_LEN))?;
        f.read_exact(&mut body)?;

        let mut records = Vec::new();
        let mut blobs = Vec::new();
        let mut pos = 0usize;
        while pos + 5 <= body.len() {
            let tag = body[pos];
            let len = u32::from_le_bytes(body[pos + 1..pos + 5].try_into().unwrap()) as usize;
            pos += 5;
            if pos + len > body.len() {
                // 記録中にクラッシュした場合の末尾切れ。読めたところまでを返す。
                break;
            }
            let payload = &body[pos..pos + len];
            match tag {
                TAG_RECORD => {
                    records.push(postcard::from_bytes(payload).map_err(|e| bad(&e.to_string()))?)
                }
                TAG_BLOB => blobs.push(payload.to_vec()),
                other => return Err(bad(&format!("unknown frame tag {other}"))),
            }
            pos += len;
        }

        Ok(Trace { records, blobs, strings })
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("dram-core-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    /// 形式はこのクレートの外部契約なので、往復が壊れたら即座に落ちるようにしておく。
    #[test]
    fn roundtrip_preserves_records_strings_and_blobs() {
        let path = tmp("roundtrip.dram");

        let mut strings = StringTable::new();
        let f = strings.intern("mymod::foo");
        let m = strings.intern("phase-1");

        let mut w = TraceWriter::create(&path).unwrap();

        let mut input = Vec::new();
        let mut push = |w: &mut TraceWriter, r: Record, input: &mut Vec<Record>| {
            w.write_record(&r).unwrap();
            input.push(r);
        };

        push(&mut w, Record { tick: 0, wall_ns: 10, tid: 0, event: Event::Mark { label: m } }, &mut input);
        push(
            &mut w,
            Record { tick: 1, wall_ns: 20, tid: 0, event: Event::Enter { func: f, sp: 0x7fff_0000 } },
            &mut input,
        );

        // blob は参照する Record の直前に書く。
        let b0 = w.write_blob(&[0xde, 0xad, 0xbe, 0xef]).unwrap();
        push(
            &mut w,
            Record {
                tick: 2,
                wall_ns: 30,
                tid: 0,
                event: Event::StackDelta { base: 0x7fff_1000, span: 4096, sp: 0x7fff_0000, blob: b0 },
            },
            &mut input,
        );

        let b1 = w.write_blob(&[1, 2, 3]).unwrap();
        push(
            &mut w,
            Record {
                tick: 3,
                wall_ns: 40,
                tid: 1,
                event: Event::BlockData { addr: u64::MAX, len: 3, blob: b1 },
            },
            &mut input,
        );

        assert_eq!(w.records_written(), input.len() as u64);
        assert_eq!(w.blobs_written(), 2);
        w.finish(&strings).unwrap();

        let trace = TraceReader::read(&path).unwrap();
        assert_eq!(trace.records, input);
        assert_eq!(trace.blob(b0), &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(trace.blob(b1), &[1, 2, 3]);
        assert_eq!(trace.blob_bytes(), 7);
        assert_eq!(trace.strings.resolve(f), "mymod::foo");
        assert_eq!(trace.strings.resolve(m), "phase-1");
    }

    /// `finish` を呼ばずに死んだトレースは、黙って壊れたデータを返すのではなく
    /// エラーになってほしい。
    #[test]
    fn unfinished_trace_is_rejected() {
        let path = tmp("unfinished.dram");
        let mut w = TraceWriter::create(&path).unwrap();
        w.write_record(&Record { tick: 0, wall_ns: 0, tid: 0, event: Event::Dealloc { addr: 8, size: 8 } })
            .unwrap();
        drop(w);
        assert!(TraceReader::read(&path).is_err());
    }
}
