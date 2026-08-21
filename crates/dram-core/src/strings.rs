//! 文字列インターン。
//!
//! レコードを固定小サイズに保つため、関数名などは ID に潰してファイル末尾の表に置く。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StrId(pub u32);

impl StrId {
    pub const INVALID: StrId = StrId(u32::MAX);
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StringTable {
    entries: Vec<String>,
    #[serde(skip)]
    index: HashMap<&'static str, u32>,
}

impl StringTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// `&'static str` 限定なのは意図的。計装マクロが渡すのは常にリテラル由来なので、
    /// これでキーの所有権を持たずに引ける (= 検索経路でアロケーションが起きない)。
    pub fn intern(&mut self, s: &'static str) -> StrId {
        if let Some(&id) = self.index.get(s) {
            return StrId(id);
        }
        let id = self.entries.len() as u32;
        self.entries.push(s.to_owned());
        self.index.insert(s, id);
        StrId(id)
    }

    pub fn get(&self, id: StrId) -> Option<&str> {
        self.entries.get(id.0 as usize).map(String::as_str)
    }

    /// 表示用。未知 ID でも落とさない。
    pub fn resolve(&self, id: StrId) -> &str {
        self.get(id).unwrap_or("<unknown>")
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
