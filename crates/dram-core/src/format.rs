//! `.dram` トレースファイル形式。
//!
//! ```text
//! "DRAMTRC\0"  u32 version
//! [ u16 len | postcard(Record) ] *          <- 記録中にストリームで追記
//! postcard(StringTable)                      <- 終了時に追記
//! u64 string_table_offset
//! "DRAMEND\0"
//! ```
//!
//! 文字列表を末尾に置くのは、記録中は表がまだ確定しないため。読む側は末尾から
//! オフセットを引いて表を先に読み、その後で本体を復号する。

use crate::{Record, StringTable};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"DRAMTRC\0";
const END_MAGIC: &[u8; 8] = b"DRAMEND\0";
const VERSION: u32 = 1;
const FOOTER_LEN: u64 = 8 + 8; // offset + end magic

/// 1 レコードの postcard 表現の上限。全フィールドが varint 最大長になっても収まる。
const MAX_RECORD: usize = 128;

pub struct TraceWriter {
    out: BufWriter<File>,
    written: u64,
}

impl TraceWriter {
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        out.write_all(MAGIC)?;
        out.write_all(&VERSION.to_le_bytes())?;
        Ok(Self { out, written: 0 })
    }

    /// レコードを 1 件追記する。
    ///
    /// **この関数はヒープを一切触らない。** `GlobalAlloc` の内側から呼ばれるため、
    /// エンコード先はスタック上の固定配列、書き出し先は容量固定の `BufWriter` に限る。
    pub fn write_record(&mut self, rec: &Record) -> io::Result<()> {
        let mut buf = [0u8; MAX_RECORD];
        let encoded = postcard::to_slice(rec, &mut buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let len = encoded.len() as u16;
        self.out.write_all(&len.to_le_bytes())?;
        self.out.write_all(encoded)?;
        self.written += 1;
        Ok(())
    }

    pub fn records_written(&self) -> u64 {
        self.written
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
    pub strings: StringTable,
}

pub struct TraceReader;

impl TraceReader {
    pub fn read(path: impl AsRef<Path>) -> io::Result<Trace> {
        let mut f = File::open(path)?;
        let total = f.seek(SeekFrom::End(0))?;
        if total < 12 + FOOTER_LEN {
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
        if table_offset > table_end {
            return Err(bad("string table offset out of range"));
        }

        // ヘッダ
        f.seek(SeekFrom::Start(0))?;
        let mut header = [0u8; 12];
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
        let mut body = vec![0u8; (table_offset - 12) as usize];
        f.seek(SeekFrom::Start(12))?;
        f.read_exact(&mut body)?;

        let mut records = Vec::new();
        let mut pos = 0usize;
        while pos + 2 <= body.len() {
            let len = u16::from_le_bytes(body[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            if pos + len > body.len() {
                // 記録中にクラッシュした場合の末尾切れ。読めたところまでを返す。
                break;
            }
            let rec: Record =
                postcard::from_bytes(&body[pos..pos + len]).map_err(|e| bad(&e.to_string()))?;
            records.push(rec);
            pos += len;
        }

        Ok(Trace { records, strings })
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;

    /// 形式はこのクレートの外部契約なので、往復が壊れたら即座に落ちるようにしておく。
    #[test]
    fn roundtrip_preserves_records_and_strings() {
        let dir = std::env::temp_dir().join("dram-core-roundtrip");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.dram");

        let mut strings = StringTable::new();
        let f = strings.intern("mymod::foo");
        let m = strings.intern("phase-1");

        let input = vec![
            Record { tick: 0, wall_ns: 10, tid: 0, event: Event::Mark { label: m } },
            Record { tick: 1, wall_ns: 20, tid: 0, event: Event::Enter { func: f, sp: 0x7fff_0000 } },
            Record {
                tick: 2,
                wall_ns: 30,
                tid: 1,
                event: Event::Alloc { addr: u64::MAX, size: 1 << 40, align: 64 },
            },
            Record {
                tick: 3,
                wall_ns: 40,
                tid: 0,
                event: Event::Leave { func: f, sp: 0x7fff_0000 },
            },
        ];

        let mut w = TraceWriter::create(&path).unwrap();
        for r in &input {
            w.write_record(r).unwrap();
        }
        assert_eq!(w.records_written(), input.len() as u64);
        w.finish(&strings).unwrap();

        let trace = TraceReader::read(&path).unwrap();
        assert_eq!(trace.records, input);
        assert_eq!(trace.strings.resolve(f), "mymod::foo");
        assert_eq!(trace.strings.resolve(m), "phase-1");
    }

    /// `finish` を呼ばずに死んだトレースは、黙って壊れたデータを返すのではなく
    /// エラーになってほしい。
    #[test]
    fn unfinished_trace_is_rejected() {
        let dir = std::env::temp_dir().join("dram-core-unfinished");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.dram");

        let mut w = TraceWriter::create(&path).unwrap();
        w.write_record(&Record { tick: 0, wall_ns: 0, tid: 0, event: Event::Dealloc { addr: 8, size: 8 } })
            .unwrap();
        drop(w);

        assert!(TraceReader::read(&path).is_err());
    }
}
