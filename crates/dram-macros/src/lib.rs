//! `#[dram::trace]` — 関数にフレーム計装を挿す。
//!
//! - 引数なし: 関数の出入り (`Enter` / `Leave`) だけを記録する。
//! - `#[dram::trace(vars)]`: 加えて、本体直下の単純な `let x = ...;` を
//!   変数スロットとして記録する。
//!
//! `vars` が本体直下の `let` に限られるのは意図的で、ネストしたブロックや
//! 分割パターンまで書き換えると、束縛の寿命とドロップ順の対応が読みにくくなる。
//! 深いところを見たいときは内側の関数にも `#[trace]` を付ける方が素直。

use proc_macro::TokenStream;
use quote::quote;
use syn::{Ident, ItemFn, Pat, Stmt};

#[proc_macro_attribute]
pub fn trace(attr: TokenStream, item: TokenStream) -> TokenStream {
    let track_vars = match parse_options(attr) {
        Ok(v) => v,
        Err(e) => return e.to_compile_error().into(),
    };

    let mut func: ItemFn = match syn::parse(item) {
        Ok(f) => f,
        Err(e) => return e.to_compile_error().into(),
    };

    let name = func.sig.ident.to_string();
    if track_vars {
        instrument_lets(&mut func);
    }

    let body = &func.block;
    // module_path! を前置して、同名関数がモジュール違いで潰れないようにする。
    // sp は**計装対象の関数のフレーム内**で取る必要がある。`__frame` の中で
    // 取ると、そちらのフレーム (対象より深い位置) の値になってしまう。
    let instrumented = quote! {{
        let __dram_frame = ::dram::__frame(concat!(module_path!(), "::", #name), ::dram::sp!());
        #body
    }};

    func.block = Box::new(syn::parse2(instrumented).expect("dram: generated block must parse"));
    quote!(#func).into()
}

fn parse_options(attr: TokenStream) -> syn::Result<bool> {
    if attr.is_empty() {
        return Ok(false);
    }
    let ident: Ident = syn::parse(attr)?;
    if ident == "vars" {
        Ok(true)
    } else {
        Err(syn::Error::new(ident.span(), "dram: expected `vars` or no argument"))
    }
}

/// 本体直下の `let x = ...;` の直後に、スロット登録の `let` を差し込む。
///
/// スロットガードは対象の束縛より**後**に宣言されるので、ドロップ順の規則により
/// 対象より先に落ちる。つまり `VarDeath` は変数の実際の破棄の直前に出る。
fn instrument_lets(func: &mut ItemFn) {
    let mut out: Vec<Stmt> = Vec::with_capacity(func.block.stmts.len() * 2);

    for stmt in std::mem::take(&mut func.block.stmts) {
        let slot = match &stmt {
            // 初期化子のない `let x;` を拾うと、未初期化の束縛に `&x` を取ることになり
            // コンパイルが通らなくなる。初期化子があるものだけを対象にする。
            Stmt::Local(local) if local.init.is_some() => match &local.pat {
                // `ref` / `mut` 以外の装飾やサブパターンが付くものは対象外にする。
                Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none() => Some(p.ident.clone()),
                Pat::Type(ty) => match &*ty.pat {
                    Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none() => Some(p.ident.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };

        out.push(stmt);

        if let Some(ident) = slot {
            let var_name = ident.to_string();
            let guard = Ident::new(&format!("__dram_slot_{var_name}"), ident.span());
            // `_x` のような束縛から `__dram_slot__x` が生まれるため、
            // 生成した名前が non_snake_case を踏まないように抑制しておく。
            let registration: Stmt = syn::parse_quote! {
                #[allow(non_snake_case)]
                let #guard = ::dram::__slot_of(#var_name, &#ident, ::dram::sp!());
            };
            out.push(registration);
        }
    }

    func.block.stmts = out;
}
