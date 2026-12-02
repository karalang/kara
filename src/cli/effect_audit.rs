//! The library effects audit's dump (`KARAC_EFFECT_AUDIT=<path>`): for
//! every library function or method `karac check` read, its `with` clause,
//! what the effect checker inferred from its body (or seeded, for a
//! builtin), and the MIR native table's entry, one JSON object per line.
//! `scripts/effect-audit.py` runs it over a program that names every baked
//! module (with `KARAC_CHECK_LIBRARY_BODIES=1 KARAC_CHECK_PRUNE=0`, so the
//! bodies are checked) and sorts the rows into under-declared,
//! over-declared and native mismatches.

use crate::ast::{ImplItem, Item, TypeKind};
use crate::effectchecker::{DeclaredEffects, EffectCheckResult, EffectSet};

fn set_json(set: &EffectSet) -> String {
    let mut v: Vec<String> = set.effects.iter().map(|t| t.effect.to_string()).collect();
    v.sort();
    v.dedup();
    strings_json(&v)
}

fn strings_json(v: &[String]) -> String {
    let items: Vec<String> = v.iter().map(|s| format!("{s:?}")).collect();
    format!("[{}]", items.join(","))
}

fn declared_json(d: Option<&DeclaredEffects>) -> String {
    match d {
        Some(DeclaredEffects::Explicit(set)) => set_json(set),
        Some(DeclaredEffects::PolymorphicWithFixed(set)) => {
            format!("{{\"polymorphic\":true,\"fixed\":{}}}", set_json(set))
        }
        Some(DeclaredEffects::Polymorphic) => "{\"polymorphic\":true}".to_string(),
        Some(DeclaredEffects::None) | None => "null".to_string(),
    }
}

/// Writes the dump when `KARAC_EFFECT_AUDIT` names a path. `text` is the
/// checked source (the program, then the library from `user_len`).
pub(crate) fn dump(
    program: &crate::ast::Program,
    effects: &EffectCheckResult,
    text: &str,
    user_len: usize,
) {
    let Ok(path) = std::env::var("KARAC_EFFECT_AUDIT") else {
        return;
    };
    let line_of = |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1;
    let mut out = String::new();
    // A trait's default methods and the library's trait impl methods written
    // in Kāra are neither natives nor seeded: the seeds below skip them. A
    // default walked with the library's bodies in reaches every
    // implementor's methods (`Iterator.eq` a receiver's `next`), which no
    // caller is charged at check, where those bodies are set aside.
    let mut kara_trait_methods: std::collections::HashSet<String> = Default::default();
    for item in &program.items {
        match item {
            Item::TraitDef(t) if t.span.offset >= user_len => {
                for it in &t.items {
                    if let crate::ast::TraitItem::Method(m) = it {
                        if m.body.is_some() {
                            kara_trait_methods.insert(format!("{}.{}", t.name, m.name));
                        }
                    }
                }
            }
            Item::ImplBlock(imp) if imp.trait_name.is_some() && imp.span.offset >= user_len => {
                let TypeKind::Path(p) = &imp.target_type.kind else {
                    continue;
                };
                let Some(ty) = p.segments.last() else {
                    continue;
                };
                for it in &imp.items {
                    if let ImplItem::Method(m) = it {
                        if !m.attributes.iter().any(|a| a.is_bare("compiler_builtin")) {
                            kara_trait_methods.insert(format!("{ty}.{}", m.name));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut row = |key: String, ty: &str, method: &str, f: &crate::ast::Function| {
        if f.span.offset < user_len {
            return;
        }
        let builtin = f.attributes.iter().any(|a| a.is_bare("compiler_builtin"));
        let inferred = effects
            .inferred_effects
            .get(&key)
            .map(set_json)
            .unwrap_or_else(|| "[]".to_string());
        let native = crate::mir::effects::native_effect_names(ty, method)
            .map(|v| {
                let mut v = v;
                v.sort();
                v.dedup();
                strings_json(&v)
            })
            .unwrap_or_else(|| "null".to_string());
        let header = text[f.span.offset.min(text.len())..]
            .lines()
            .next()
            .unwrap_or("")
            .trim();
        out.push_str(&format!(
            "{{\"key\":{key:?},\"line\":{},\"pub\":{},\"builtin\":{builtin},\"declared\":{},\"inferred\":{inferred},\"native\":{native},\"header\":{header:?}}}\n",
            line_of(f.span.offset),
            f.is_pub,
            declared_json(effects.declared_effects.get(&key)),
        ));
    };
    for item in &program.items {
        match item {
            Item::Function(f) => row(f.name.clone(), &f.name, "", f),
            Item::ImplBlock(imp) => {
                let TypeKind::Path(p) = &imp.target_type.kind else {
                    continue;
                };
                let Some(ty) = p.segments.last() else {
                    continue;
                };
                for it in &imp.items {
                    if let ImplItem::Method(m) = it {
                        let key = match &imp.trait_name {
                            Some(_) => continue,
                            None => format!("{ty}.{}", m.name),
                        };
                        row(key, ty, &m.name, m);
                    }
                }
            }
            _ => {}
        }
    }
    // The rest the checker knows (the legacy baked declarations and its
    // seeds), with what a caller is charged for each.
    let mut seen: std::collections::HashSet<String> = out
        .lines()
        .filter_map(|l| l.split("\"key\":").nth(1))
        .filter_map(|r| r.split("\",").next())
        .map(|k| k.trim_start_matches('"').to_string())
        .collect();
    let mut rest: Vec<&String> = effects
        .declared_effects
        .keys()
        .chain(effects.inferred_effects.keys())
        .collect();
    rest.sort();
    for key in rest {
        if !seen.insert(key.clone()) || kara_trait_methods.contains(key) {
            continue;
        }
        let (ty, method) = match key.split_once('.') {
            Some((t, m)) => (t, m),
            None => (key.as_str(), ""),
        };
        let inferred = effects
            .inferred_effects
            .get(key)
            .map(set_json)
            .unwrap_or_else(|| "[]".to_string());
        let native = crate::mir::effects::native_effect_names(ty, method)
            .map(|mut v| {
                v.sort();
                v.dedup();
                strings_json(&v)
            })
            .unwrap_or_else(|| "null".to_string());
        out.push_str(&format!(
            "{{\"key\":{key:?},\"line\":0,\"pub\":{},\"builtin\":null,\"declared\":{},\"inferred\":{inferred},\"native\":{native},\"header\":\"\"}}\n",
            effects.function_visibility.get(key).copied().unwrap_or(false),
            declared_json(effects.declared_effects.get(key)),
        ));
    }
    let _ = std::fs::write(path, out);
}

/// With `KARAC_EFFECT_AUDIT_STRIP=1`: drop the `with` clause of every
/// library function with a Kāra body (not a `#[compiler_builtin]` stub, and
/// not one written `with _` or `with E`), and check it as a private one, so
/// the effects the checker infers for it are what its body performs. The
/// builtins keep their clauses: those are the natives' declared effects,
/// which the audit compares with the MIR table on their own.
pub(crate) fn strip_library_clauses(program: &mut crate::ast::Program, user_len: usize) {
    if std::env::var("KARAC_EFFECT_AUDIT_STRIP").as_deref() != Ok("1") {
        return;
    }
    let strip = |f: &mut crate::ast::Function| {
        if f.span.offset < user_len || f.attributes.iter().any(|a| a.is_bare("compiler_builtin")) {
            return;
        }
        let concrete = f.effects.as_ref().is_some_and(|l| {
            l.items.iter().all(|i| {
                matches!(
                    i,
                    crate::ast::EffectItem::Verb(_) | crate::ast::EffectItem::Group(_)
                )
            })
        });
        if concrete {
            f.effects = None;
            f.is_pub = false;
        }
    };
    for item in &mut program.items {
        match item {
            Item::Function(f) => strip(f),
            Item::ImplBlock(imp) => {
                for it in &mut imp.items {
                    if let ImplItem::Method(m) = it {
                        strip(m);
                    }
                }
            }
            _ => {}
        }
    }
}
