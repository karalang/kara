//! Provider specialisation (core semantics §14.3, §14.4; B-2026-10-20-9).
//!
//! The builder emits a call on a resource, `R.m(args)`, as a call of a
//! body-less `R.m`, and `with_provider[R](p, f)` as a call of a body-less
//! `with_provider[R]` ([`super::effects::ResourceDecl`]). Effect inference
//! then decides which resources each function reaches. This pass makes that
//! real. Each function that reaches a bound resource is copied once for each
//! provider type it runs under, takes a hidden `ref P` or `mut ref P`
//! parameter for it after its own, and passes it on to its callees. A call on
//! the resource calls the provider type's method with the hidden parameter as
//! its receiver. `with_provider` keeps `p` in a local, calls its closure's
//! copy for `P` with a borrow of it, then drops the closure and `p`.
//!
//! A closure that reaches a bound resource and is made into a function value
//! (`apply(|| tick())`, an `Erase` cast) is called through that value, where
//! no hidden argument can follow it, so it carries its providers instead: the
//! value holds a copy of the closure with a borrow of each provider after its
//! captures, and the copy of its body reads them from there (B-2026-10-23-9).
//! It cannot outlive the providers: `karac check` refuses a closure that
//! uses a bound resource escaping the `with_provider` (§14.5).
//!
//! A resource with a default provider (§14.7) that no `with_provider`
//! overrides on the way takes no parameter: a call on it builds the
//! (field-less) default where it is made, as the builder does for a program
//! that never binds the resource.

use std::collections::{BTreeMap, BTreeSet};

use super::effects::{Access, ResourceDecl};
use super::interp::Program;
use super::place_ty::place_ty;
use super::syntax::*;
use super::ty::{Ty, TyInterner};
use crate::ids::{DefId, NodeId};
use crate::ty::TyKind as SK;

/// What a resource is bound to where a function runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Binding {
    /// The resource's default provider, of this type, built where it is
    /// used.
    Default(Ty),
    /// A provider of this type, reached through a hidden parameter, whose
    /// methods run with the bindings of the environment this indexes
    /// ([`Spec::envs`]): those in scope where it was bound, which a nearer
    /// binding of the same resource does not change (core semantics §14.4,
    /// B-2026-11-25-50).
    Bound(Ty, u32),
}

type Env = BTreeMap<String, Binding>;
type Needs = BTreeMap<String, Access>;

/// One provider a body can reach: a resource and its binding. A body
/// takes a hidden parameter for each it reaches (core semantics §14.3):
/// the bindings of its own environment it uses, and those that the
/// providers among them were bound under and use in turn.
type Key = (String, Binding);

/// How deep the bindings of one resource may nest through their
/// providers' own environments before specialisation stops: a provider
/// that uses its resource's outer binding, bound again on every round of
/// a recursion, would need a copy per depth.
const MAX_NEST: usize = 16;

/// What the pass needs to know about a body before any is rewritten.
struct Sig {
    def: DefId,
    args: Vec<Ty>,
    /// The type of the first parameter (a closure's environment, a
    /// method's receiver).
    first: Option<Ty>,
    /// The closure type of a closure body's environment, if it is one.
    closure: Option<Ty>,
    /// The parameter types and the return type.
    params: Vec<Ty>,
    ret: Ty,
    /// Whether the body is the library's, after the program's own text.
    library: bool,
}

/// A copy of a closure's body that reads its providers from its
/// environment: the closure type that carries them, and per resource the
/// field holding its borrow and whether it is `mut`.
#[derive(Clone)]
struct Carried {
    ty: Ty,
    def: DefId,
    fields: Vec<(Key, u32, bool)>,
}

/// The ambient native a default provider's method is (core semantics
/// §14.7, §14.10): `OsEnv.var` is `Env.var` and `OsStdout.write` is
/// `Stdout.print`, called without the receiver, which carries nothing.
/// `None` for a type that is no library default.
pub fn os_default(base: &str, method: &str) -> Option<(&'static str, String)> {
    let resource = match base {
        "OsEnv" => "Env",
        "OsClock" => "Clock",
        "OsRandom" => "RandomSource",
        "OsStdout" => "Stdout",
        "OsStderr" => "Stderr",
        "OsStdin" => "Stdin",
        "OsFileSystem" => "FileSystem",
        _ => return None,
    };
    let method = match (resource, method) {
        ("Stdout" | "Stderr", "write") => "print",
        _ => method,
    };
    Some((resource, method.to_string()))
}

/// The fused native that prints for `r.m` outside an override:
/// `Stdout.println` is `println`, which takes the format parts and builds
/// no `String` (core semantics §14.10). `None` for any other call.
pub fn fused_print(r: &str, m: &str) -> Option<&'static str> {
    Some(match (r, m) {
        ("Stdout", "print") => "print",
        ("Stdout", "println") => "println",
        ("Stderr", "print") => "eprint",
        ("Stderr", "println") => "eprintln",
        _ => return None,
    })
}

/// The `File` methods that, in a program binding `FileSystem`, are calls
/// on the resource (core semantics §14.11): `f.read(buf)` is
/// `FileSystem.file_read(f, buf)`, so the code that makes it takes the
/// provider as any call on `FileSystem` does, and a task or `par` branch
/// that reads a file is checked like one that calls the provider.
pub const FILE_OPS: [&str; 8] = [
    "read",
    "write",
    "flush",
    "sync_all",
    "sync_data",
    "seek",
    "set_len",
    "metadata",
];

/// The HTTP client and socket natives that, in a program binding
/// `Network`, are calls on the resource (core semantics §14.12), with the
/// call that stands for each: a client call, `bind` or `connect` reaches
/// the provider under an override, and an operation on a socket the
/// native, which finds the provider a socket opened under one belongs to.
pub const NET_ROUTES: [(&str, &str); 9] = [
    ("Client.get", "http_get"),
    ("Client.post", "http_post"),
    ("RequestBuilder.send", "http_send"),
    ("TcpListener.bind", "tcp_bind"),
    ("TcpStream.connect", "tcp_connect"),
    ("TcpListener.accept", "tcp_accept"),
    ("TcpStream.read", "tcp_read"),
    ("TcpStream.write", "tcp_write"),
    ("TcpStream.shutdown_write", "tcp_shutdown_write"),
];

/// The types whose network calls a `Network` provider does not serve
/// (core semantics §14.12): UDP, TLS, WebSocket and the servers. Under an
/// override of `Network` the check refuses a call of the library's
/// function of one that reaches the network (`E_PROVIDER_UNSUPPORTED`),
/// so that a test never reaches the real network by accident.
pub const NET_UNSUPPORTED: [&str; 5] = [
    "UdpSocket",
    "TlsListener",
    "TlsStream",
    "WebSocket",
    "Server",
];

/// Is `name` a function of one of the [`NET_UNSUPPORTED`] types?
pub fn net_unsupported(name: &str) -> bool {
    name.split_once('.')
        .is_some_and(|(t, _)| NET_UNSUPPORTED.contains(&t))
}

/// Is `b` the library's, after the program's own `user_len` bytes? Its
/// terminators' places say; a body with none is the compiler's.
pub fn is_library(b: &Body, user_len: Option<usize>) -> bool {
    let at = b
        .blocks
        .iter()
        .map(|bb| bb.terminator.source_info.span)
        .find(|s| s.line > 0);
    match (at, user_len) {
        (Some(s), Some(n)) => s.offset >= n,
        _ => true,
    }
}

/// What [`specialise`] finds a program's overrides cannot do, which the
/// check reports and every backend refuses.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// A call of the library's [`NET_UNSUPPORTED`] function `callee`
    /// under an override of `Network` (§14.12).
    Unsupported { callee: String },
    /// A provider's handle method uses a resource overridden where the
    /// provider is bound (§14.11, §14.12): the message.
    HandleUsesOverride { text: String },
    /// A coercion to `dyn` of a type whose methods reach a provider-rooted
    /// resource, or one overridden at the coercion (`E_DYN_PROVIDER`,
    /// design.md §9): the message.
    DynProvider { text: String },
    /// Bindings nested more than [`MAX_NEST`] deep through their
    /// providers' environments (`E_PROVIDER_NEST`, §14.4): the message.
    NestTooDeep { text: String },
}

/// A [`Refusal`] and where it is: the call, or the `with_provider` call or
/// `providers` block that binds the provider; `resource` is `Network` or
/// the resource the handle method uses.
pub type Refused = (super::effects::NoProvider, Refusal);

/// The `E_DYN_PROVIDER` message for a coercion of `vt.concrete` to
/// `vt.name` whose method `m` uses resource `r`, for the reason `why`
/// (design.md §9).
pub fn dyn_provider_text(tys: &TyInterner, vt: &Vtable, m: &str, r: &str, why: &str) -> String {
    let dyn_ty = &vt.name;
    let bound = dyn_ty.strip_prefix("dyn ").unwrap_or(dyn_ty);
    let bound = bound.strip_suffix(" + CrossTask").unwrap_or(bound);
    format!(
        "`{}` as a `{dyn_ty}` cannot carry a provider, and its `{m}` uses `{r}`, {why} \
         (design.md §9, E_DYN_PROVIDER): take a generic parameter (`[T: {bound}]`) instead",
        tys.display(vt.concrete)
    )
}

/// Why a coercion in `main` (no hidden parameter, so a `dyn` it makes
/// can only run with the defaults) cannot reach resource `r`, which has
/// no default, when the statement at `span` in `block` is one: the
/// `E_DYN_PROVIDER` text, rather than the generic no-provider one
/// (B-2026-11-02-33).
pub fn main_dyn_refusal(
    program: &Program,
    tys: &TyInterner,
    body: &Body,
    block: BasicBlock,
    span: crate::token::Span,
    r: &str,
    needs: &BTreeMap<String, BTreeMap<String, Access>>,
) -> Option<String> {
    let idx = body.blocks[block.index()]
        .statements
        .iter()
        .find_map(|st| match &st.kind {
            StatementKind::Assign(_, Rvalue::Cast(CastKind::ToDyn(idx), _, _))
                if st.source_info.span == span =>
            {
                Some(*idx)
            }
            _ => None,
        })?;
    let vt = program.vtables.get(idx as usize)?;
    let m = vt
        .slots
        .iter()
        .chain(&vt.clone)
        .chain(vt.starts.iter().flatten())
        .find(|m| needs.get(*m).is_some_and(|n| n.contains_key(r)))?;
    Some(dyn_provider_text(
        tys,
        vt,
        m,
        r,
        "which has no default, so only a provider supplies it",
    ))
}

/// The resources whose open handles a provider can serve (§14.11, §14.12):
/// a `with_provider` or `providers` block of one registers its provider's
/// handle methods, these, for as long as it runs. The interpreter calls
/// the methods a provider writes; the compiled runtime the library's
/// code-returning `__` ones and `close`.
pub fn handle_methods(r: &str) -> Option<&'static [&'static str]> {
    match r {
        "FileSystem" => Some(&["read_handle", "write_handle", "close", "__read", "__write"]),
        "Network" => Some(&[
            "read_stream",
            "write_stream",
            "close",
            "accept",
            "shutdown",
            "__read",
            "__write",
            "__accept",
            "__shutdown",
        ]),
        _ => None,
    }
}

/// The calls on `FileSystem` or `Network` that stand for a native: the
/// native, which takes the same arguments in and out of an override.
/// `open_file` (path, flags) is `File.open_flags`; under an override it
/// opens through the provider instead (`Spec::open_via`), as `tcp_bind`
/// and `tcp_connect` call its `__bind` and `__connect`.
pub fn file_native(r: &str, m: &str) -> Option<String> {
    if r == "Network" {
        return NET_ROUTES
            .iter()
            .find(|(_, call)| *call == m)
            .map(|(native, _)| native.to_string());
    }
    if r != "FileSystem" {
        return None;
    }
    if m == "open_file" {
        return Some("File.open_flags".to_string());
    }
    let op = m.strip_prefix("file_")?;
    FILE_OPS.contains(&op).then(|| format!("File.{op}"))
}

/// The provider method a call `r.m` reaches: `m` itself, or for the calls
/// that stand for something else, the method that serves them (`print`
/// writes, `open_file` opens, `file_read` reads through `read_handle`).
pub fn via_method<'m>(r: &str, m: &'m str) -> &'m str {
    match (r, m) {
        (_, _) if fused_print(r, m).is_some() => "write",
        ("FileSystem", "open_file") => "open",
        ("FileSystem", "file_read") => "read_handle",
        ("FileSystem", "file_write") => "write_handle",
        ("Network", "http_get") => "__get",
        ("Network", "http_post") => "__post",
        ("Network", "http_send") => "__send_builder",
        ("Network", "tcp_bind") => "__bind",
        ("Network", "tcp_connect") => "__connect",
        ("Network", "tcp_accept") => "accept",
        ("Network", "tcp_read") => "read_stream",
        ("Network", "tcp_write") => "write_stream",
        ("Network", "tcp_shutdown_write") => "shutdown",
        _ => m,
    }
}

/// `OpenOptions`' bits for `File.open`, `File.create` and `File.append`
/// (read 1, write 2, append 4, truncate 8, create 16; io.kara).
fn open_flags(m: &str) -> Option<u128> {
    Some(match m {
        "open" => 1,
        "create" => 2 | 8 | 16,
        "append" => 4 | 16,
        _ => return None,
    })
}

/// In a program that binds `FileSystem`, its `File` natives become calls
/// on the resource (core semantics §14.11): an open is
/// `FileSystem.open_file(path, flags)`, and an operation on an open file
/// `FileSystem.file_<op>`. Runs before effect inference, which then sees
/// them as the resource's, so `specialise` passes the provider to the code
/// that makes them. A program with no binding of `FileSystem` is left as it
/// is.
pub fn route_files(program: &mut Program, tys: &TyInterner) {
    if !program.resources.contains_key("FileSystem") {
        return;
    }
    let i64t = tys.int(super::ty::IntTy::I64);
    for body in program.bodies.values_mut() {
        for bb in &mut body.blocks {
            let TerminatorKind::Call { func, args, .. } = &mut bb.terminator.kind else {
                continue;
            };
            let Operand::Const(Const {
                kind: ConstKind::FnDef(inst),
                ..
            }) = func
            else {
                continue;
            };
            let Some((base, m)) = inst.name.split_once('.') else {
                continue;
            };
            let new = match (base, m, args.as_mut_slice()) {
                ("File", _, [path]) if open_flags(m).is_some() => {
                    let flags = Operand::Const(Const {
                        ty: i64t,
                        kind: ConstKind::Scalar(open_flags(m).unwrap_or(0)),
                    });
                    *args = vec![path.clone(), flags];
                    "FileSystem.open_file".to_string()
                }
                // `OpenOptions { flags }`, behind the `ref self`.
                ("OpenOptions", "open", [Operand::Move(o) | Operand::Copy(o), path]) => {
                    let flags = Operand::Copy(o.project(ProjElem::Deref).field(0, i64t));
                    *args = vec![path.clone(), flags];
                    "FileSystem.open_file".to_string()
                }
                ("File", op, _) if FILE_OPS.contains(&op) => format!("FileSystem.file_{op}"),
                _ => continue,
            };
            *func = fn_def(tys, DefId(u32::MAX), Vec::new(), new);
        }
    }
}

/// In a program that binds `Network`, its socket natives become calls on
/// the resource (core semantics §14.12, [`NET_ROUTES`]), as
/// [`route_files`] does for `FileSystem`. A program with no binding of
/// `Network` is left as it is.
pub fn route_network(program: &mut Program, tys: &TyInterner) {
    if !program.resources.contains_key("Network") {
        return;
    }
    for body in program.bodies.values_mut() {
        for bb in &mut body.blocks {
            let TerminatorKind::Call {
                func:
                    func @ Operand::Const(Const {
                        kind: ConstKind::FnDef(_),
                        ..
                    }),
                ..
            } = &mut bb.terminator.kind
            else {
                continue;
            };
            let Operand::Const(Const {
                kind: ConstKind::FnDef(inst),
                ..
            }) = &*func
            else {
                continue;
            };
            // A program's own `TcpStream` has bodies, not natives.
            if inst.def != DefId(u32::MAX) {
                continue;
            }
            if let Some((_, call)) = NET_ROUTES.iter().find(|(n, _)| *n == inst.name) {
                *func = fn_def(tys, DefId(u32::MAX), Vec::new(), format!("Network.{call}"));
            }
        }
    }
}

/// Closure types made here take their ids from this one down, far from the
/// ids the resolver hands out.
const CARRIED_DEFS: u32 = u32::MAX - 1;

/// Whether `def` is a closure type made to carry its providers
/// ([`Spec::carry_request`]).
pub(super) fn is_carried(def: DefId) -> bool {
    def.0 > CARRIED_DEFS - (1 << 20) && def.0 <= CARRIED_DEFS
}

/// Rewrites `program`, built with resource placeholders, so that every
/// provider is passed explicitly. `needs` is effect inference's
/// [`super::effects::EffectReport::providers`] for the program as built.
/// What an override cannot do is returned, not an error, so that the
/// check can report each with its place; a program with any runs nowhere.
pub fn specialise(
    program: &mut Program,
    tys: &TyInterner,
    needs: &BTreeMap<String, Needs>,
) -> Result<Vec<Refused>, String> {
    if program.resources.is_empty() {
        return Ok(Vec::new());
    }
    let user_len = program.user_source_len;
    let mut sigs = BTreeMap::new();
    for (name, b) in &program.bodies {
        let first = b.args().next().map(|l| b.local(l).ty);
        let closure = first.and_then(|t| {
            let t = tys.pointee(t).unwrap_or(t);
            matches!(tys.tcx().kind(t), SK::Closure { .. }).then_some(t)
        });
        sigs.insert(
            name.clone(),
            Sig {
                def: b.instance.def,
                args: b.instance.args.clone(),
                first,
                closure,
                params: b.args().map(|l| b.local(l).ty).collect(),
                ret: b.locals[0].ty,
                library: is_library(b, user_len),
            },
        );
    }
    let resources = program.resources.clone();
    let vtables = program.vtables.clone();
    let mut s = Spec {
        tys,
        resources: &resources,
        vtables: &vtables,
        needs,
        sigs: &sigs,
        queued: BTreeMap::new(),
        queue: Vec::new(),
        carried: BTreeMap::new(),
        refused: Vec::new(),
        current: String::new(),
        around: BTreeMap::new(),
        file_uses: Vec::new(),
        handle_refused: BTreeSet::new(),
        envs: Vec::new(),
        env_ids: BTreeMap::new(),
    };
    // A body that reaches only resources with a default runs against the
    // defaults under its own name; it is also the template of its copies.
    let templates: BTreeMap<String, Body> = program
        .bodies
        .iter()
        .filter(|(n, _)| needs.get(*n).is_some_and(|n| !n.is_empty()))
        .map(|(n, b)| (n.clone(), b.clone()))
        .collect();
    let mut removed = Vec::new();
    let names: Vec<String> = program.bodies.keys().cloned().collect();
    for name in names {
        let mut env = Env::new();
        let mut rooted = true;
        for (r, access) in needs.get(&name).into_iter().flatten() {
            match resources.get(r).map(|d| (d.default, d.default_stateful)) {
                // A body that writes a default with state runs only under
                // an override (§14.14): `main` writing one was refused.
                Some((Some(_), true)) if *access == Access::Writes => rooted = false,
                Some((Some(t), _)) => {
                    env.insert(r.clone(), Binding::Default(t));
                }
                _ => rooted = false,
            }
        }
        if !rooted {
            removed.push(name);
            continue;
        }
        s.queued.insert(name.clone(), ());
        let body = program.bodies.get_mut(&name).unwrap();
        s.rewrite(&name, body, &env)?;
    }
    while let Some((template, env, name)) = s.queue.pop() {
        let mut body = templates[&template].clone();
        body.instance.name = name.clone();
        s.rewrite(&template, &mut body, &env)?;
        if program.tracked.contains(&template) {
            program.tracked.insert(name.clone());
        }
        if program.public.contains(&template) {
            program.public.insert(name.clone());
        }
        program.bodies.insert(name, body);
    }
    for name in removed {
        if !s.queued.contains_key(&name) {
            program.bodies.remove(&name);
        }
    }
    s.judge_file_uses();
    Ok(s.refused)
}

struct Spec<'p> {
    tys: &'p TyInterner,
    resources: &'p BTreeMap<String, ResourceDecl>,
    vtables: &'p [Vtable],
    needs: &'p BTreeMap<String, Needs>,
    sigs: &'p BTreeMap<String, Sig>,
    /// The name of every body made or kept.
    queued: BTreeMap<String, ()>,
    /// Copies still to make: template, environment, name.
    queue: Vec<(String, Env, String)>,
    /// The closure body copies that carry their providers, by name.
    carried: BTreeMap<String, Carried>,
    /// What the overrides cannot do, each once.
    refused: Vec<Refused>,
    /// The body being rewritten, and per body copy the resources bound
    /// around a call that reaches it, which its own environment leaves
    /// out when it does not use them (B-2026-11-15-18).
    current: String,
    around: BTreeMap<String, BTreeSet<String>>,
    /// The program's uses of a file of a bound `FileSystem` provider: the
    /// site, the provider's type, the handle methods it can run and the
    /// resources bound in the body's own environment. Judged once every
    /// copy's `around` is known.
    file_uses: Vec<(
        super::effects::NoProvider,
        Ty,
        &'static [&'static str],
        BTreeSet<String>,
    )>,
    /// A provider type and a resource its handle methods use that its
    /// binding site already refused.
    handle_refused: BTreeSet<(Ty, String)>,
    /// The environments bound providers' methods run with, indexed by
    /// [`Binding::Bound`], each once.
    envs: Vec<Env>,
    env_ids: BTreeMap<Env, u32>,
}

/// One body being rewritten under one environment.
struct Fx<'b> {
    body: &'b mut Body,
    /// What each resource is bound to in the block being rewritten.
    env: Env,
    /// Where each provider the block can reach is: behind a hidden
    /// parameter, in a carried closure's environment, or in a `providers`
    /// block's local.
    hidden: BTreeMap<Key, Place>,
}

impl Spec<'_> {
    /// The index of `env` in [`Self::envs`].
    fn intern(&mut self, env: Env) -> u32 {
        if let Some(&i) = self.env_ids.get(&env) {
            return i;
        }
        let i = self.envs.len() as u32;
        self.envs.push(env.clone());
        self.env_ids.insert(env, i);
        i
    }

    /// What the methods of `t`, bound to `r`, need: the resources they
    /// run with, from where `t` was bound.
    fn provider_needs(&self, r: &str, t: Ty) -> Needs {
        let mut out = Needs::new();
        let methods = self.resources.get(r).and_then(|d| d.impls.get(&t));
        for m in methods.into_iter().flat_map(|ms| ms.values()) {
            for (q, a) in self.needs.get(m).into_iter().flatten() {
                let e = out.entry(q.clone()).or_insert(*a);
                if *a == Access::Writes {
                    *e = Access::Writes;
                }
            }
        }
        out
    }

    /// The providers a body under `env` that needs `needs` reaches, each
    /// with whether it writes: the bindings of `env` it uses, and through
    /// each, the bindings its provider's methods use where it was bound.
    fn reach(&self, env: &Env, needs: &Needs) -> BTreeMap<Key, Access> {
        let mut out = BTreeMap::new();
        self.reach_into(env, needs, &mut out);
        out
    }

    fn reach_into(&self, env: &Env, needs: &Needs, out: &mut BTreeMap<Key, Access>) {
        for (r, a) in needs {
            let Some(b @ Binding::Bound(t, o)) = env.get(r).copied() else {
                continue;
            };
            let e = out.entry((r.clone(), b)).or_insert(*a);
            if *a == Access::Writes {
                *e = Access::Writes;
            }
            let inner = self.provider_needs(r, t);
            self.reach_into(&self.envs[o as usize], &inner, out);
        }
    }

    /// Every binding reachable from `env`'s, whatever it needs.
    fn reach_all(&self, env: &Env, out: &mut BTreeSet<Key>) {
        for (r, b) in env {
            if let Binding::Bound(_, o) = b {
                if out.insert((r.clone(), *b)) {
                    self.reach_all(&self.envs[*o as usize], out);
                }
            }
        }
    }

    /// How many bindings nest in `b`, through its providers' environments.
    fn depth(&self, b: Binding) -> usize {
        match b {
            Binding::Default(_) => 0,
            Binding::Bound(_, o) => {
                1 + self.envs[o as usize]
                    .values()
                    .map(|b| self.depth(*b))
                    .max()
                    .unwrap_or(0)
            }
        }
    }

    /// The binding of `r` to a provider of type `pt` made where `env` is in
    /// force (a `with_provider` or `providers` block): the provider's
    /// methods run with `env`'s bindings of what they use, never this one
    /// (core semantics §14.4). An older binding of `r` to the same type
    /// under the same bindings that is still reachable (through another
    /// provider's environment) would be the same key, so the new one then
    /// also records the binding it shadows, which tells them apart.
    /// The binding, and the refusal when it nests too deep.
    fn bind(&mut self, env: &Env, r: &str, pt: Ty) -> Result<(Binding, Option<String>), String> {
        let pn = self.provider_needs(r, pt);
        let outer: Env = env
            .iter()
            .filter(|(q, _)| pn.contains_key(*q))
            .map(|(q, b)| (q.clone(), *b))
            .collect();
        let o = self.intern(outer.clone());
        let mut b = Binding::Bound(pt, o);
        let mut seen = BTreeSet::new();
        let mut rest = env.clone();
        rest.remove(r);
        self.reach_all(&rest, &mut seen);
        self.reach_all(&outer, &mut seen);
        if seen.iter().any(|(n, bb)| n == r && *bb == b) {
            let mut outer = outer;
            if let Some(old) = env.get(r) {
                outer.insert(r.to_string(), *old);
            }
            let o = self.intern(outer);
            b = Binding::Bound(pt, o);
            if seen.iter().any(|(n, bb)| n == r && *bb == b) {
                return Err(format!(
                    "providers: two bindings of `{r}` to `{}` under the same providers are \
                     both reachable here, which specialisation cannot tell apart",
                    self.tys.display(pt)
                ));
            }
        }
        if self.depth(b) > MAX_NEST {
            let text = format!(
                "binding `{r}` to `{}` here nests more than {MAX_NEST} provider bindings, \
                 each bound where the one before it is in scope and used by its methods, \
                 which need a copy per binding (core semantics §14.4, E_PROVIDER_NEST); a \
                 recursion that binds it on every round never stops: bind it once, outside \
                 the recursion",
                self.tys.display(pt)
            );
            // The program runs nowhere; an earlier binding of `r` to the
            // same type stands for this one, so that a recursion's copies
            // stop (one is always found there: only a repeat grows a chain
            // without end).
            let mut chain = BTreeSet::new();
            self.reach_all(env, &mut chain);
            let earlier = chain
                .into_iter()
                .find(|(q, e)| q == r && matches!(e, Binding::Bound(t, _) if *t == pt))
                .map(|(_, e)| e);
            return Ok((earlier.unwrap_or(b), Some(text)));
        }
        Ok((b, None))
    }

    /// How a binding shows in a copy's name: the provider type, and the
    /// bindings its methods run with that are not the defaults.
    fn show(&self, r: &str, b: Binding) -> String {
        let (Binding::Bound(t, _) | Binding::Default(t)) = b;
        let mut out = self.tys.display(t).to_string();
        if let Binding::Bound(_, o) = b {
            let inner: Vec<String> = self.envs[o as usize]
                .iter()
                .filter(|(q, b)| matches!(b, Binding::Bound(..)) || *q == r)
                .map(|(q, b)| format!("{q}={}", self.show(q, *b)))
                .collect();
            if !inner.is_empty() {
                out.push_str(&format!("<{}>", inner.join(", ")));
            }
        }
        out
    }

    /// The name of `template`'s copy under `env` (restricted to what it
    /// needs), queued if it is new.
    fn request(&mut self, template: &str, env: &Env) -> Result<String, String> {
        let mut around = self.around.get(&self.current).cloned().unwrap_or_default();
        around.extend(
            env.iter()
                .filter(|(_, b)| matches!(b, Binding::Bound(..)))
                .map(|(r, _)| r.clone()),
        );
        let (env, name) = self.copy_name(template, env)?;
        self.around.entry(name.clone()).or_default().extend(around);
        if name != template && self.queued.insert(name.clone(), ()).is_none() {
            self.queue.push((template.to_string(), env, name.clone()));
        }
        Ok(name)
    }

    /// `env` restricted to what `template` needs, and the name of
    /// `template`'s copy under it (its own name when nothing is bound).
    fn copy_name(&self, template: &str, env: &Env) -> Result<(Env, String), String> {
        let env: Env = match self.needs.get(template) {
            Some(n) => n
                .keys()
                .map(|r| {
                    env.get(r).map(|b| (r.clone(), *b)).ok_or_else(|| {
                        format!("providers: `{template}` needs `{r}` and nothing supplies it")
                    })
                })
                .collect::<Result<_, _>>()?,
            None => Env::new(),
        };
        let bound: Vec<String> = env
            .iter()
            .filter_map(|(r, b)| match b {
                Binding::Bound(..) => Some(format!("{r}={}", self.show(r, *b))),
                Binding::Default(_) => None,
            })
            .collect();
        if bound.is_empty() {
            return Ok((env, template.to_string()));
        }
        let name = format!("{template}{{{}}}", bound.join(", "));
        Ok((env, name))
    }

    /// Rewrites `body`, a copy of `template`, under `env`.
    fn rewrite(&mut self, template: &str, body: &mut Body, env: &Env) -> Result<(), String> {
        let needs = self.needs.get(template).cloned().unwrap_or_default();
        self.current = body.instance.name.clone();
        let mut fx = Fx {
            body,
            env: env.clone(),
            hidden: BTreeMap::new(),
        };
        if let Some(c) = self.carried.get(&fx.body.instance.name).cloned() {
            // Its providers are in its environment, after the captures.
            fx.body.instance.def = c.def;
            // A function item's copy is given the environment a closure
            // body has, as its first parameter (B-2026-11-19-138).
            if self.sigs.get(template).is_some_and(|s| s.closure.is_none()) {
                let et = self.tys.tcx().reference(c.ty, false);
                fx.prepend_env(et);
            }
            let env_l = Local(1);
            let t = fx.body.local(env_l).ty;
            let (ty, by_ref) = match self.tys.tcx().kind(t) {
                SK::Ref(_) => (self.tys.tcx().reference(c.ty, false), true),
                SK::MutRef(_) => (self.tys.tcx().reference(c.ty, true), true),
                _ => (c.ty, false),
            };
            fx.body.locals[env_l.index()].ty = ty;
            let mut at = Place::local(env_l);
            if by_ref {
                at = at.project(ProjElem::Deref);
            }
            for (key, k, mutable) in &c.fields {
                let Binding::Bound(pt, _) = key.1 else {
                    continue;
                };
                let rt = self.tys.tcx().reference(pt, *mutable);
                fx.hidden
                    .insert(key.clone(), at.field(*k, rt).project(ProjElem::Deref));
            }
        } else {
            // The hidden parameters, after the body's own: one for each
            // provider it can reach (core semantics §14.3).
            let mut params = Vec::new();
            for (key, a) in self.reach(env, &needs) {
                if let Binding::Bound(t, _) = key.1 {
                    let rt = self.tys.tcx().reference(t, a == Access::Writes);
                    params.push((key, rt));
                }
            }
            if !params.is_empty() {
                fx.add_params(&params);
            }
        }
        let hidden = fx.hidden.clone();
        let provided = std::mem::take(&mut fx.body.provided);
        // The binding each `providers` block makes, under the bindings
        // around it (core semantics §14.4, §14.8), by the block's first
        // basic block: the same in every block it covers.
        let mut region_binding: Vec<Option<Binding>> = vec![None; provided.len()];
        for (i, p) in provided.iter().enumerate().rev() {
            let Some(&first) = p.blocks.first() else {
                continue;
            };
            let mut around = env.clone();
            for (j, q) in provided.iter().enumerate().skip(i + 1).rev() {
                if let (true, Some(b)) = (q.blocks.contains(&first), region_binding[j]) {
                    around.insert(q.resource.clone(), b);
                }
            }
            let t = fx.body.local(p.local).ty;
            let (b, deep) = self.bind(&around, &p.resource, t)?;
            if let Some(text) = deep {
                self.refuse(&fx, first, &p.resource, Refusal::NestTooDeep { text });
            }
            region_binding[i] = Some(b);
        }
        for i in 0..fx.body.blocks.len() {
            let bb = BasicBlock(i as u32);
            // A `providers` block binds its resources to its locals, the
            // innermost last (core semantics §14.8).
            fx.env = env.clone();
            fx.hidden = hidden.clone();
            for (j, p) in provided.iter().enumerate().rev() {
                if !p.blocks.contains(&bb) {
                    continue;
                }
                let Some(b) = region_binding[j] else {
                    continue;
                };
                fx.env.insert(p.resource.clone(), b);
                fx.hidden
                    .insert((p.resource.clone(), b), Place::local(p.local));
            }
            self.carry_erased(&mut fx, bb)?;
            self.carry_native(&mut fx, bb, template)?;
            self.check_values(&fx, bb)?;
            self.refuse_dyn(&fx, bb);
            self.refuse_handle_uses(&fx, bb, template);
            let TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                ..
            } = &fx.body.blocks[i].terminator.kind
            else {
                continue;
            };
            let callee = inst.name.clone();
            self.refuse_unsupported(&fx, bb, template, &callee);
            let extent = callee
                .split_once('.')
                .filter(|(r, m)| {
                    handle_methods(r).is_some()
                        && matches!(*m, "enter" | "exit")
                        && self.resources.contains_key(*r)
                })
                .map(|(r, m)| (r.to_string(), m == "enter"));
            if let Some((r, enter)) = extent {
                if enter {
                    // A `providers` block's: its handle methods run with
                    // the resources outside the block's own binding of `r`.
                    let mut outer = env.clone();
                    let mut own = provided
                        .iter()
                        .rev()
                        .filter(|p| p.blocks.contains(&bb))
                        .collect::<Vec<_>>();
                    if let Some(i) = own.iter().rposition(|p| p.resource == r) {
                        own.remove(i);
                    }
                    for p in own {
                        let j = provided.iter().position(|q| std::ptr::eq(q, p)).unwrap();
                        if let Some(b) = region_binding[j] {
                            outer.insert(p.resource.clone(), b);
                        }
                    }
                    self.region_extent(&mut fx, bb, &r, &outer)?;
                }
                continue;
            }
            if let Some(r) = callee
                .strip_prefix("with_provider[")
                .and_then(|r| r.strip_suffix(']'))
                .filter(|r| self.resources.contains_key(*r))
            {
                self.with_provider(&mut fx, bb, r)?;
            } else if let Some((r, m)) = callee
                .split_once('.')
                .filter(|(r, _)| self.resources.contains_key(*r))
                .filter(|_| !self.sigs.contains_key(&callee))
            {
                self.resource_call(&mut fx, bb, r, m)?;
            } else if self.needs.get(&callee).is_some_and(|n| !n.is_empty()) {
                self.plain_call(&mut fx, bb, &callee)?;
            }
        }
        Ok(())
    }

    /// A call of `callee`, which reaches resources: its copy for this
    /// environment, with the hidden arguments it takes.
    fn plain_call(&mut self, fx: &mut Fx, bb: BasicBlock, callee: &str) -> Result<(), String> {
        let new = self.request(callee, &fx.env)?;
        let env = fx.env.clone();
        let extra = self.hidden_args(fx, bb, callee, &env, &BTreeMap::new())?;
        let sig = &self.sigs[callee];
        let (def, args) = (sig.def, sig.args.clone());
        let TerminatorKind::Call {
            func, args: ops, ..
        } = &mut fx.body.blocks[bb.index()].terminator.kind
        else {
            unreachable!()
        };
        *func = fn_def(self.tys, def, args, new);
        ops.extend(extra);
        Ok(())
    }

    /// The hidden arguments of a call of `callee`, whose copy runs under
    /// `env`, from `fx`: a reborrow of each provider it reaches, from
    /// `fx`'s own, or the local `local` holds for one this call binds.
    fn hidden_args(
        &self,
        fx: &mut Fx,
        bb: BasicBlock,
        callee: &str,
        env: &Env,
        local: &BTreeMap<Key, Local>,
    ) -> Result<Vec<Operand>, String> {
        let needs = self.needs.get(callee).cloned().unwrap_or_default();
        for r in needs.keys() {
            if !env.contains_key(r) {
                return Err(format!(
                    "providers: in `{}`, `{callee}` needs `{r}` and nothing supplies it",
                    fx.body.instance.name
                ));
            }
        }
        let mut out = Vec::new();
        for (key, a) in self.reach(env, &needs) {
            let mutable = a == Access::Writes;
            if let Some(&l) = local.get(&key) {
                out.push(fx.borrow(bb, Place::local(l), mutable, self.tys));
                continue;
            }
            let p = fx.hidden.get(&key).cloned().ok_or_else(|| {
                format!(
                    "providers: in `{}`, `{callee}` reaches `{}`'s provider `{}`, which \
                     nothing here holds",
                    fx.body.instance.name,
                    key.0,
                    self.show(&key.0, key.1)
                )
            })?;
            out.push(fx.borrow(bb, p, mutable, self.tys));
        }
        Ok(out)
    }

    /// `R.m(args)`: the bound provider's method, with the provider as its
    /// receiver.
    fn resource_call(
        &mut self,
        fx: &mut Fx,
        bb: BasicBlock,
        r: &str,
        m: &str,
    ) -> Result<(), String> {
        let decl = &self.resources[r];
        let binding = *fx.env.get(r).ok_or_else(|| {
            format!(
                "providers: in `{}`, a call on `{r}` with no provider",
                fx.body.instance.name
            )
        })?;
        let bb = match (binding, m) {
            (Binding::Bound(..), "http_get" | "http_post") => self.owned_texts(fx, bb),
            _ => bb,
        };
        if let Some(native) = file_native(r, m) {
            match (binding, m) {
                (Binding::Bound(..), "open_file") => return self.open_via(fx, bb, r),
                // The provider's `__get`, `__post`, `__send_builder`,
                // `__bind` or `__connect`, below.
                (
                    Binding::Bound(..),
                    "http_get" | "http_post" | "http_send" | "tcp_bind" | "tcp_connect",
                ) => {}
                // Out of an override and in one alike, an operation on an
                // open `File` or socket is the native, which finds the
                // provider a handle opened under one belongs to (core
                // semantics §14.11, §14.12).
                _ => {
                    let TerminatorKind::Call { func, .. } =
                        &mut fx.body.blocks[bb.index()].terminator.kind
                    else {
                        unreachable!()
                    };
                    *func = fn_def(self.tys, DefId(u32::MAX), Vec::new(), native);
                    return Ok(());
                }
            }
        }
        if let Some(native) = fused_print(r, m) {
            return match binding {
                Binding::Default(_) => {
                    let TerminatorKind::Call { func, .. } =
                        &mut fx.body.blocks[bb.index()].terminator.kind
                    else {
                        unreachable!()
                    };
                    *func = fn_def(self.tys, DefId(u32::MAX), Vec::new(), native.to_string());
                    Ok(())
                }
                Binding::Bound(..) => self.print_to(fx, bb, r, m == "println"),
            };
        }
        let (Binding::Bound(t, _) | Binding::Default(t)) = binding;
        let method = decl
            .impls
            .get(&t)
            .and_then(|ms| ms.get(m).or_else(|| ms.get(via_method(r, m))))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "providers: `{}` has no method `{m}` for `{r}`",
                    self.tys.display(t)
                )
            })?;
        let mutable = match self.sigs.get(&method).and_then(|s| s.first) {
            Some(first) => match self.tys.tcx().kind(first) {
                SK::MutRef(_) => true,
                SK::Ref(_) => false,
                _ => {
                    return Err(format!(
                        "providers: `{method}` takes its provider by value, which a call \
                         through `{r}` cannot give it (core semantics §14.2)"
                    ))
                }
            },
            None => decl.methods.get(m).copied().unwrap_or(false),
        };
        let recv = match (binding, decl.default_static) {
            (Binding::Bound(..), _) => {
                let p = fx.src(r)?;
                fx.borrow(bb, p, mutable, self.tys)
            }
            (Binding::Default(t), Some(i)) => {
                // A default with state is read-only (§14.14): a `mut ref
                // self` method on it would be a global every task writes.
                if mutable && decl.default_stateful {
                    return Err(format!(
                        "providers: `{r}.{m}` takes `mut ref self`, but `{r}`'s default \
                         `{}` has fields, so outside an override the call would write a \
                         global every task shares (core semantics §14.14, \
                         E_STATEFUL_DEFAULT): make it take `self`, or bind a provider with \
                         `with_provider`",
                        self.tys.display(t)
                    ));
                }
                Operand::Const(Const {
                    ty: self.tys.tcx().reference(t, mutable),
                    kind: ConstKind::Static(i),
                })
            }
            (Binding::Default(t), None) => {
                let v = fx.temp(t);
                fx.push(
                    bb,
                    StatementKind::Assign(
                        Place::local(v),
                        Rvalue::Aggregate(
                            AggregateKind::Adt {
                                ty: t,
                                variant: VariantIdx(0),
                            },
                            Vec::new(),
                        ),
                    ),
                );
                fx.borrow(bb, Place::local(v), mutable, self.tys)
            }
        };
        let (name, def, args, extra) = if self.sigs.contains_key(&method) {
            // A bound provider's method runs with the bindings where it was
            // bound; the default's, with those here (core semantics §14.4).
            let env = match binding {
                Binding::Bound(_, o) => self.envs[o as usize].clone(),
                Binding::Default(_) => fx.env.clone(),
            };
            let new = self.request(&method, &env)?;
            let extra = self.hidden_args(fx, bb, &method, &env, &BTreeMap::new())?;
            let sig = &self.sigs[&method];
            (new, sig.def, sig.args.clone(), extra)
        } else {
            (method, DefId(u32::MAX), Vec::new(), Vec::new())
        };
        let TerminatorKind::Call {
            func, args: ops, ..
        } = &mut fx.body.blocks[bb.index()].terminator.kind
        else {
            unreachable!()
        };
        *func = fn_def(self.tys, def, args, name);
        ops.insert(0, recv);
        ops.extend(extra);
        Ok(())
    }

    /// A client call's text arguments as the natives take them, where a
    /// literal (`c.get("http://..")`) stays a view, made `String`s for the
    /// library's `__get` / `__post`, which own them (core semantics
    /// §14.12): each literal formatted into a temporary before the call.
    /// The block that makes the call.
    fn owned_texts(&mut self, fx: &mut Fx, bb: BasicBlock) -> BasicBlock {
        let string = self.tys.tcx().intern(SK::Str);
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let mut at = bb;
        let TerminatorKind::Call { args, .. } = &fx.body.blocks[bb.index()].terminator.kind else {
            unreachable!()
        };
        for i in 0..args.len() {
            let mut call = fx.body.blocks[at.index()].terminator.kind.clone();
            let TerminatorKind::Call { args, .. } = &mut call else {
                unreachable!()
            };
            // A literal, or a borrowed `String` (`c.get(url)` with a `url:
            // String` passes `&url`): either is a view the library's
            // `__get` / `__post` would read as the `String` it owns
            // (B-2026-11-03-18). The receiver, a `ref Client`, is not text.
            let lit = args[i].clone();
            let ty = match &lit {
                Operand::Const(c) => c.ty,
                Operand::Copy(p) | Operand::Move(p) if p.projection.is_empty() => {
                    fx.body.local(p.local).ty
                }
                _ => continue,
            };
            let tcx = self.tys.tcx();
            let viewed = match tcx.kind(ty) {
                SK::StaticStr => true,
                SK::Ref(t) | SK::MutRef(t) => matches!(tcx.kind(t), SK::Str | SK::StaticStr),
                _ => false,
            };
            if !viewed {
                continue;
            }
            let text = fx.temp(string);
            args[i] = Operand::Move(Place::local(text));
            let next = fx.block(call, info);
            fx.body.blocks[at.index()].terminator.kind = TerminatorKind::Call {
                func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), "format".to_string()),
                args: vec![lit],
                destination: Place::local(text),
                target: Some(next),
                unwind: UnwindAction::Abort,
            };
            at = next;
        }
        at
    }

    /// `print` / `println` on a stream bound to a provider (core semantics
    /// §14.10): the parts formatted into a `String` (with the newline for
    /// `println`), the provider's `write` called with a view of it, and
    /// the `String` dropped.
    fn print_to(&mut self, fx: &mut Fx, bb: BasicBlock, r: &str, line: bool) -> Result<(), String> {
        let TerminatorKind::Call {
            args: mut parts,
            destination,
            target,
            ..
        } = fx.body.blocks[bb.index()].terminator.kind.clone()
        else {
            unreachable!()
        };
        let here = fx.body.instance.name.clone();
        let after = target
            .ok_or_else(|| format!("providers: in `{here}`, a `{r}` print that does not return"))?;
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let tcx = self.tys.tcx();
        let (string, view) = (tcx.intern(SK::Str), tcx.intern(SK::StaticStr));
        if line {
            parts.push(Operand::Const(Const {
                ty: view,
                kind: ConstKind::Str("\n".to_string()),
            }));
        }
        let text = fx.temp(string);
        let viewed = fx.temp(view);
        // The write, its view of the text, then the text's drop.
        let drop_text = fx.block(
            TerminatorKind::Drop {
                place: Place::local(text),
                target: after,
                unwind: UnwindAction::Abort,
            },
            info,
        );
        let write = fx.block(
            TerminatorKind::Call {
                func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), format!("{r}.write")),
                args: vec![Operand::Move(Place::local(viewed))],
                destination,
                target: Some(drop_text),
                unwind: UnwindAction::Abort,
            },
            info,
        );
        let as_view = fx.block(TerminatorKind::Goto { target: write }, info);
        let text_ref = fx.borrow(as_view, Place::local(text), false, self.tys);
        fx.body.blocks[as_view.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(
                self.tys,
                DefId(u32::MAX),
                Vec::new(),
                "String.as_str".to_string(),
            ),
            args: vec![text_ref],
            destination: Place::local(viewed),
            target: Some(write),
            unwind: UnwindAction::Abort,
        };
        fx.body.blocks[bb.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), "format".to_string()),
            args: parts,
            destination: Place::local(text),
            target: Some(as_view),
            unwind: UnwindAction::Abort,
        };
        // The write is a call on the resource like any other.
        self.resource_call(fx, write, r, "write")
    }

    /// `FileSystem.open_file(path, flags)` under an override (core
    /// semantics §14.11): the provider's `open` with the options, then
    /// `File.adopt`, which makes the `File` of the id it returned, tied to
    /// this provider.
    fn open_via(&mut self, fx: &mut Fx, bb: BasicBlock, r: &str) -> Result<(), String> {
        let TerminatorKind::Call {
            args,
            destination,
            target,
            ..
        } = fx.body.blocks[bb.index()].terminator.kind.clone()
        else {
            unreachable!()
        };
        let here = fx.body.instance.name.clone();
        let [path, flags] = args.as_slice() else {
            return Err(format!(
                "providers: in `{here}`, an open without a path and flags"
            ));
        };
        let (Some(Binding::Bound(t, _)) | Some(Binding::Default(t))) = fx.env.get(r).copied()
        else {
            unreachable!()
        };
        let open = self.resources[r]
            .impls
            .get(&t)
            .and_then(|ms| ms.get("open"))
            .cloned()
            .ok_or_else(|| format!("providers: `{}` has no `open`", self.tys.display(t)))?;
        let sig = self
            .sigs
            .get(&open)
            .ok_or_else(|| format!("providers: no body for `{open}`"))?;
        let (opts_ref, res) = match sig.params.as_slice() {
            [_, _, o] => (*o, sig.ret),
            _ => {
                return Err(format!(
                    "providers: `{open}` is not `open(self, path, opts)`"
                ))
            }
        };
        let opts_ty = self
            .tys
            .pointee(opts_ref)
            .ok_or_else(|| format!("providers: `{open}` takes its options by value"))?;
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let after = target
            .ok_or_else(|| format!("providers: in `{here}`, an open that does not return"))?;
        let (bb, path) = self.path_view(fx, bb, path.clone())?;
        let opts = fx.temp(opts_ty);
        fx.push(
            bb,
            StatementKind::Assign(
                Place::local(opts),
                Rvalue::Aggregate(
                    AggregateKind::Adt {
                        ty: opts_ty,
                        variant: VariantIdx(0),
                    },
                    vec![flags.clone()],
                ),
            ),
        );
        let opts_arg = fx.borrow(bb, Place::local(opts), false, self.tys);
        let id = fx.temp(res);
        let adopt = fx.block(TerminatorKind::Goto { target: after }, info);
        let provider = fx.borrow(adopt, fx.src(r)?, true, self.tys);
        fx.body.blocks[adopt.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(
                self.tys,
                DefId(u32::MAX),
                Vec::new(),
                "File.adopt".to_string(),
            ),
            args: vec![provider, Operand::Move(Place::local(id))],
            destination,
            target: Some(after),
            unwind: UnwindAction::Abort,
        };
        fx.body.blocks[bb.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), format!("{r}.open")),
            args: vec![path.clone(), opts_arg],
            destination: Place::local(id),
            target: Some(adopt),
            unwind: UnwindAction::Abort,
        };
        // The open is a call on the resource like any other.
        self.resource_call(fx, bb, r, "open")
    }

    /// The path of an open as the provider's `open(self, path: Str, ..)`
    /// takes it. The natives read a path behind a reference or as a view,
    /// so `File.open(p)` with `p: String` passes `&p`; the provider's
    /// body would read that pointer as a `Str`, a pointer and a length,
    /// and open a garbage path (B-2026-11-09-71). A borrowed or owned
    /// `String` is viewed with `String.as_str` before the call. Returns
    /// the block that makes the call, and the path to pass.
    fn path_view(
        &mut self,
        fx: &mut Fx,
        bb: BasicBlock,
        path: Operand,
    ) -> Result<(BasicBlock, Operand), String> {
        let tcx = self.tys.tcx();
        let ty = fx.operand_ty(&path, self.tys)?;
        let recv = match tcx.kind(ty) {
            SK::Ref(t) | SK::MutRef(t) if matches!(tcx.kind(t), SK::Str) => path,
            SK::Str => match &path {
                Operand::Copy(p) | Operand::Move(p) => fx.borrow(bb, p.clone(), false, self.tys),
                Operand::Const(_) => return Ok((bb, path)),
            },
            _ => return Ok((bb, path)),
        };
        let view = fx.temp(tcx.intern(SK::StaticStr));
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let call = fx.body.blocks[bb.index()].terminator.kind.clone();
        let next = fx.block(call, info);
        fx.body.blocks[bb.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(
                self.tys,
                DefId(u32::MAX),
                Vec::new(),
                "String.as_str".to_string(),
            ),
            args: vec![recv],
            destination: Place::local(view),
            target: Some(next),
            unwind: UnwindAction::Abort,
        };
        Ok((next, Operand::Move(Place::local(view))))
    }

    /// `with_provider[R](p, f)`: `p` kept in a local while `f`'s copy for
    /// `p`'s type runs with a borrow of it, then the closure and `p`
    /// dropped (core semantics §14.4).
    fn with_provider(&mut self, fx: &mut Fx, bb: BasicBlock, r: &str) -> Result<(), String> {
        let here = fx.body.instance.name.clone();
        let TerminatorKind::Call {
            args,
            destination,
            target,
            ..
        } = fx.body.blocks[bb.index()].terminator.kind.clone()
        else {
            unreachable!()
        };
        let [p, f] = args.as_slice() else {
            return Err(format!(
                "providers: in `{here}`, `with_provider[{r}]` takes a provider and a closure"
            ));
        };
        let pt = fx.operand_ty(p, self.tys)?;
        let ft = fx.operand_ty(f, self.tys)?;
        // The body `f` runs: a closure's, or a function item's.
        let (callee, env_arg) = match (self.tys.tcx().kind(ft), f) {
            (SK::Closure { .. }, Operand::Move(fp) | Operand::Copy(fp)) => {
                let callee = self
                    .sigs
                    .iter()
                    .find(|(_, s)| s.closure == Some(ft))
                    .map(|(n, _)| n.clone())
                    .ok_or_else(|| format!("providers: in `{here}`, no body for the closure"))?;
                (callee, Some(fp.clone()))
            }
            (
                _,
                Operand::Const(Const {
                    kind: ConstKind::FnDef(inst),
                    ..
                }),
            ) if self.sigs.contains_key(&inst.name) => (inst.name.clone(), None),
            _ => {
                return Err(format!(
                    "providers: in `{here}`, a `with_provider[{r}]` whose second argument is \
                     not a closure or a function is not lowered yet"
                ))
            }
        };
        let pv = fx.temp(pt);
        fx.push(
            bb,
            StatementKind::Assign(Place::local(pv), Rvalue::Use(p.clone())),
        );
        let entered = fx.body.blocks[bb.index()].statements.len();
        let mut env = fx.env.clone();
        let (b, deep) = self.bind(&fx.env, r, pt)?;
        if let Some(text) = deep {
            self.refuse(fx, bb, r, Refusal::NestTooDeep { text });
        }
        env.insert(r.to_string(), b);
        let new = self.request(&callee, &env)?;
        let mut ops = Vec::new();
        // The closure's environment: by value, or a borrow of it that is
        // dropped after the call.
        let mut drop_f = None;
        if let Some(fp) = env_arg {
            let first = self.sigs[&callee].first;
            match first.map(|t| self.tys.tcx().kind(t)) {
                Some(SK::Ref(_)) => {
                    ops.push(fx.borrow(bb, fp.clone(), false, self.tys));
                    drop_f = Some(fp);
                }
                Some(SK::MutRef(_)) => {
                    ops.push(fx.borrow(bb, fp.clone(), true, self.tys));
                    drop_f = Some(fp);
                }
                _ => ops.push(Operand::Move(fp)),
            }
        }
        let local = BTreeMap::from([((r.to_string(), b), pv)]);
        ops.extend(self.hidden_args(fx, bb, &callee, &env, &local)?);
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let after = target.ok_or_else(|| {
            format!("providers: in `{here}`, a `with_provider` call that does not return")
        })?;
        let drop_p = fx.block(
            TerminatorKind::Drop {
                place: Place::local(pv),
                target: after,
                unwind: UnwindAction::Abort,
            },
            info,
        );
        let next = match drop_f {
            Some(place) => fx.block(
                TerminatorKind::Drop {
                    place,
                    target: drop_p,
                    unwind: UnwindAction::Abort,
                },
                info,
            ),
            None => drop_p,
        };
        let sig = &self.sigs[&callee];
        let call = TerminatorKind::Call {
            func: fn_def(self.tys, sig.def, sig.args.clone(), new),
            args: ops,
            destination,
            target: Some(next),
            unwind: UnwindAction::Abort,
        };
        if handle_methods(r).is_some() {
            return self.file_extent(fx, bb, r, entered, pv, pt, call);
        }
        fx.body.blocks[bb.index()].terminator.kind = call;
        Ok(())
    }

    /// The call `call` of a `with_provider[FileSystem]` closure, made at
    /// the end of `bb`, inside the provider's extent (core semantics
    /// §14.11): `FileSystem.enter` registers the provider `pv` and its
    /// methods for an open file's reads, writes and close before the
    /// statements from `entered` on, which borrow it for the call, and
    /// `FileSystem.exit` ends it after, so that a file of the provider
    /// used later fails with `ProviderUnavailable` and drops quietly.
    #[allow(clippy::too_many_arguments)]
    fn file_extent(
        &mut self,
        fx: &mut Fx,
        bb: BasicBlock,
        r: &str,
        entered: usize,
        pv: Local,
        pt: Ty,
        call: TerminatorKind,
    ) -> Result<(), String> {
        let env = fx.env.clone();
        let site = format!("the `with_provider[{r}]` call");
        let handlers = self.file_handlers(fx, bb, r, &env, pt, &site)?;
        let info = fx.body.blocks[bb.index()].terminator.source_info;
        let TerminatorKind::Call {
            target: Some(next), ..
        } = call
        else {
            unreachable!()
        };
        let i64t = self.tys.int(super::ty::IntTy::I64);
        let extent = fx.temp(i64t);
        let unit = fx.temp(self.tys.unit());
        let exit = fx.block(
            TerminatorKind::Call {
                func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), format!("{r}.exit")),
                args: vec![Operand::Move(Place::local(extent))],
                destination: Place::local(unit),
                target: Some(next),
                unwind: UnwindAction::Abort,
            },
            info,
        );
        let TerminatorKind::Call {
            func,
            args,
            destination,
            unwind,
            ..
        } = call
        else {
            unreachable!()
        };
        let body = fx.block(
            TerminatorKind::Call {
                func,
                args,
                destination,
                target: Some(exit),
                unwind,
            },
            info,
        );
        let moved = fx.body.blocks[bb.index()].statements.split_off(entered);
        fx.body.blocks[body.index()].statements = moved;
        let mut args = vec![fx.borrow(bb, Place::local(pv), true, self.tys)];
        args.extend(handlers);
        fx.body.blocks[bb.index()].terminator.kind = TerminatorKind::Call {
            func: fn_def(self.tys, DefId(u32::MAX), Vec::new(), format!("{r}.enter")),
            args,
            destination: Place::local(extent),
            target: Some(body),
            unwind: UnwindAction::Abort,
        };
        Ok(())
    }

    /// Records `why` at the terminator of `bb`, once per place.
    fn refuse(&mut self, fx: &Fx, bb: BasicBlock, resource: &str, why: Refusal) {
        let span = fx.body.blocks[bb.index()].terminator.source_info.span;
        self.refuse_at(fx, bb, span, resource, why);
    }

    /// Records `why` at `span` in `bb`, once per place.
    fn refuse_at(
        &mut self,
        fx: &Fx,
        bb: BasicBlock,
        span: crate::token::Span,
        resource: &str,
        why: Refusal,
    ) {
        let site = super::effects::NoProvider {
            instance: fx.body.instance.name.clone(),
            block: bb,
            span,
            resource: resource.to_string(),
        };
        let seen = self
            .refused
            .iter()
            .any(|(s, w)| s.span == site.span && *w == why);
        if !seen {
            self.refused.push((site, why));
        }
    }

    /// Each coercion to `dyn` in `bb` whose type's methods reach a
    /// resource without a default, or one bound here: a `dyn` value has
    /// no room to carry a provider, so it runs with the defaults where it
    /// was made (design.md §9, `E_DYN_PROVIDER`).
    fn refuse_dyn(&mut self, fx: &Fx, bb: BasicBlock) {
        let mut found = Vec::new();
        for st in &fx.body.blocks[bb.index()].statements {
            let StatementKind::Assign(_, Rvalue::Cast(CastKind::ToDyn(idx), _, _)) = &st.kind
            else {
                continue;
            };
            let Some(vt) = self.vtables.get(*idx as usize) else {
                continue;
            };
            let methods = vt
                .slots
                .iter()
                .chain(&vt.clone)
                .chain(vt.starts.iter().flatten());
            for m in methods {
                for r in self.needs.get(m).into_iter().flat_map(|n| n.keys()) {
                    let rooted = self.resources.get(r).is_some_and(|d| d.default.is_some());
                    let why = match fx.env.get(r) {
                        Some(Binding::Bound(..)) if rooted => format!(
                            "overridden where it is made, by a `with_provider[{r}]` or `providers` block"
                        ),
                        _ if rooted => continue,
                        _ => "which has no default, so only a provider supplies it".to_string(),
                    };
                    let text = dyn_provider_text(self.tys, vt, m, r, &why);
                    found.push((st.source_info.span, r.clone(), text));
                }
            }
        }
        for (span, r, text) in found {
            self.refuse_at(fx, bb, span, &r, Refusal::DynProvider { text });
        }
    }

    /// A call of `callee` from a copy of `template` under an override of
    /// `Network`, refused when `callee` is the library's function of a
    /// type a provider does not serve that reaches the network (§14.12).
    /// The library's calls of them are the program's call's, not reported
    /// again.
    fn refuse_unsupported(&mut self, fx: &Fx, bb: BasicBlock, template: &str, callee: &str) {
        if !matches!(fx.env.get("Network"), Some(Binding::Bound(..)))
            || !net_unsupported(callee)
            || self.sigs.get(template).is_some_and(|s| s.library)
        {
            return;
        }
        let reaches = match self.sigs.get(callee) {
            Some(sig) => {
                sig.library
                    && self
                        .needs
                        .get(callee)
                        .is_some_and(|n| n.contains_key("Network"))
            }
            // A native.
            None => true,
        };
        if reaches {
            // As the program wrote it: `Server.serve`, not its instance.
            let end = callee.find(['{', '[']).unwrap_or(callee.len());
            let why = Refusal::Unsupported {
                callee: callee[..end].to_string(),
            };
            self.refuse(fx, bb, "Network", why);
        }
    }

    /// A use of a file in the program, at `bb`, where a resource one of
    /// the bound `FileSystem` provider's handle methods uses is overridden:
    /// the library calls those methods with every other resource at its
    /// default, so a fake's `close` that prints under a `Stdout` override
    /// would print to the real stdout (core semantics §14.11,
    /// B-2026-11-15-18). An opening or other `File` call can run any of
    /// them, a file's drop runs `close`. The library's own uses are the
    /// program's call's, not reported again.
    fn refuse_handle_uses(&mut self, fx: &Fx, bb: BasicBlock, template: &str) {
        const R: &str = "FileSystem";
        if self.sigs.get(template).is_some_and(|s| s.library) {
            return;
        }
        let Some(Binding::Bound(t, _)) = fx.env.get(R).copied() else {
            return;
        };
        // An opening, or an operation on an open file: what runs the
        // provider's handle methods (`FileSystem.read_to_string` and the
        // other path operations call the provider itself, in this scope).
        let file_api = |name: &str| {
            name == "FileSystem.open_file"
                || [
                    "FileSystem.file_",
                    "File.",
                    "OpenOptions.",
                    "BufReader",
                    "BufWriter",
                ]
                .iter()
                .any(|p| name.starts_with(p))
        };
        let methods: &[&str] = match &fx.body.blocks[bb.index()].terminator.kind {
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                ..
            } if file_api(&inst.name) => &["read_handle", "write_handle", "close"],
            TerminatorKind::Drop { place, .. } => match place_ty(fx.body, self.tys, place) {
                Ok(pt) if self.tys.display(pt.ty).contains("File") => &["close"],
                _ => return,
            },
            _ => return,
        };
        let bound = fx
            .env
            .iter()
            .filter(|(_, b)| matches!(b, Binding::Bound(..)))
            .map(|(r, _)| r.clone())
            .collect();
        let site = super::effects::NoProvider {
            instance: fx.body.instance.name.clone(),
            block: bb,
            span: fx.body.blocks[bb.index()].terminator.source_info.span,
            resource: R.to_string(),
        };
        self.file_uses.push((site, t, methods, bound));
    }

    /// Each use of a file noted by [`Self::refuse_handle_uses`] where a
    /// resource its provider's handle methods use is bound, around the
    /// body or in it: refused, naming the method and the resource.
    fn judge_file_uses(&mut self) {
        const R: &str = "FileSystem";
        let mut uses = std::mem::take(&mut self.file_uses);
        // An opening before a drop, so the report points at the opening.
        uses.sort_by_key(|u| std::cmp::Reverse(u.2.len()));
        // One report per body and problem: its open and its drop are one.
        let mut said: BTreeSet<(String, String)> = BTreeSet::new();
        for (site, t, methods, bound) in uses {
            let mut here = self.around.get(&site.instance).cloned().unwrap_or_default();
            here.extend(bound);
            for &m in methods {
                let Some(method) = self.resources[R].impls.get(&t).and_then(|ms| ms.get(m)) else {
                    continue;
                };
                for used in self.needs.get(method).into_iter().flat_map(|n| n.keys()) {
                    if used == R
                        || !here.contains(used)
                        || self
                            .handle_refused
                            .iter()
                            .any(|(tt, u)| *tt == t && u == used)
                    {
                        continue;
                    }
                    let shown = method.split_once('.').map_or(m, |(_, n)| n);
                    let text = format!(
                        "`{}.{shown}` uses `{used}`, which is overridden where this file is \
                         used; a file's `{m}` runs with every other resource at its default \
                         (core semantics §14.11)",
                        self.tys.display(t)
                    );
                    let why = Refusal::HandleUsesOverride { text };
                    let at = super::effects::NoProvider {
                        resource: used.clone(),
                        ..site.clone()
                    };
                    let Refusal::HandleUsesOverride { text } = &why else {
                        unreachable!()
                    };
                    if said.insert((at.instance.clone(), text.clone())) {
                        self.refused.push((at, why));
                    }
                }
            }
        }
    }

    /// The handle methods of the `FileSystem` provider type `pt` that a
    /// `FileSystem.enter` registers, specialised for `env`, the resources
    /// around `site`. The interpreter calls the first three; the compiled
    /// runtime, which cannot build an `IoError`, calls `close` and the
    /// last two.
    fn file_handlers(
        &mut self,
        fx: &Fx,
        bb: BasicBlock,
        r: &str,
        env: &Env,
        pt: Ty,
        site: &str,
    ) -> Result<Vec<Operand>, String> {
        let mut handlers = Vec::new();
        for &m in handle_methods(r).unwrap_or_default() {
            let method = self.resources[r]
                .impls
                .get(&pt)
                .and_then(|ms| ms.get(m))
                .cloned()
                .ok_or_else(|| format!("providers: `{}` has no `{m}`", self.tys.display(pt)))?;
            // The library calls it with no hidden arguments, so it may use
            // only resources that are at their defaults here.
            let (what, rule) = match r {
                "Network" => ("socket", "§14.12"),
                _ => ("file", "§14.11"),
            };
            // A handle method that uses one is refused (the program then
            // runs nowhere), and its copy made as if it did not.
            for used in self.needs.get(&method).into_iter().flat_map(|n| n.keys()) {
                if let Some(Binding::Bound(..)) = env.get(used) {
                    let text = format!(
                        "`{method}` uses `{used}`, which is overridden where {site} is; a \
                         {what}'s `{m}` runs with every other resource at its default (core \
                         semantics {rule})"
                    );
                    self.refuse(fx, bb, used, Refusal::HandleUsesOverride { text });
                    self.handle_refused.insert((pt, used.clone()));
                }
            }
            let name = self.request(&method, env)?;
            let sig = &self.sigs[&method];
            handlers.push(fn_def(self.tys, sig.def, sig.args.clone(), name));
        }
        Ok(handlers)
    }

    /// The `FileSystem.enter(&mut p)` a `providers { FileSystem => p }`
    /// block starts with (core semantics §14.11): `p`'s handle methods,
    /// specialised for `outer`, added after the provider.
    fn region_extent(
        &mut self,
        fx: &mut Fx,
        bb: BasicBlock,
        r: &str,
        outer: &Env,
    ) -> Result<(), String> {
        let TerminatorKind::Call { args, .. } = &fx.body.blocks[bb.index()].terminator.kind else {
            unreachable!()
        };
        let [p] = args.as_slice() else {
            return Ok(());
        };
        let rt = fx.operand_ty(p, self.tys)?;
        let pt = match self.tys.tcx().kind(rt) {
            SK::MutRef(t) => t,
            _ => return Err(format!("providers: a `{r}.enter` without its provider")),
        };
        let handlers = self.file_handlers(fx, bb, r, outer, pt, "the `providers` block")?;
        let TerminatorKind::Call { args, .. } = &mut fx.body.blocks[bb.index()].terminator.kind
        else {
            unreachable!()
        };
        args.extend(handlers);
        Ok(())
    }

    /// The bound resources the body of the closure type `t` reaches, each
    /// with whether it writes, and that body's name; `None` for another
    /// type or a closure that reaches none.
    fn carrying(&self, fx: &Fx, t: Ty) -> Option<(String, Vec<(Key, bool)>)> {
        let (template, _) = self.sigs.iter().find(|(_, s)| s.closure == Some(t))?;
        let bound: Vec<(Key, bool)> = self
            .reach(&fx.env, self.needs.get(template)?)
            .into_iter()
            .map(|(k, a)| (k, a == Access::Writes))
            .collect();
        (!bound.is_empty()).then(|| (template.clone(), bound))
    }

    /// The closure type, and the name of its body's copy, that carries
    /// `bound`'s providers for `template` (a closure body whose
    /// environment is `from`) under `env`; queued if new.
    fn carry_request(
        &mut self,
        template: &str,
        from: Ty,
        env: &Env,
        bound: &[(Key, bool)],
    ) -> Result<(Ty, String), String> {
        let (env, copy) = self.copy_name(template, env)?;
        let name = format!("{copy}.carried");
        if let Some(c) = self.carried.get(&name) {
            return Ok((c.ty, name));
        }
        // A function item (B-2026-11-19-138) captures nothing of its own:
        // its copy takes an environment of the providers alone.
        let captures = match self.tys.tcx().kind(from) {
            SK::Closure { captures, .. } => self.tys.tcx().list(captures),
            _ if self.sigs.get(template).is_some_and(|s| s.closure.is_none()) => Vec::new(),
            _ => return Err(format!("providers: `{template}` is not a closure body")),
        };
        // A `Fn` value that writes a provider (`twice(|| { Clk.bump(); .. })`)
        // keeps a `mut ref` to it, which its body writes through although
        // it borrows its environment shared: the borrow checker allows that
        // for a carried closure ([`is_carried`]) and keeps the loan, so the
        // value is neither stored nor outlives the provider (§14.5). Two
        // tasks, or a task and its spawner, using one provider while one of
        // them writes it are refused by the effect pass
        // (`effects::TaskConflict`, §14.9).
        let mut caps = captures;
        let mut fields = Vec::new();
        for (key, mutable) in bound {
            let Binding::Bound(pt, _) = key.1 else {
                continue;
            };
            fields.push((key.clone(), caps.len() as u32, *mutable));
            caps.push(self.tys.tcx().reference(pt, *mutable));
        }
        let def = DefId(CARRIED_DEFS - self.carried.len() as u32);
        let ty = self.tys.intern(super::ty::TyKind::Closure(def, caps));
        self.carried
            .insert(name.clone(), Carried { ty, def, fields });
        self.queued.insert(name.clone(), ());
        self.queue.push((template.to_string(), env, name.clone()));
        Ok((ty, name))
    }

    /// Each closure of `bb` made into a function value that reaches a bound
    /// resource: made instead as its copy carrying the providers, a
    /// borrow of each after its captures.
    fn carry_erased(&mut self, fx: &mut Fx, bb: BasicBlock) -> Result<(), String> {
        let stmts = std::mem::take(&mut fx.body.blocks[bb.index()].statements);
        let mut out = Vec::with_capacity(stmts.len());
        for st in stmts {
            let StatementKind::Assign(dst, Rvalue::Cast(CastKind::Erase, op, to)) = &st.kind else {
                out.push(st);
                continue;
            };
            let info = st.source_info;
            if let Operand::Const(Const {
                kind: ConstKind::FnDef(inst),
                ty: item_ty,
            }) = op
            {
                match self.carried_item(fx, &mut out, &inst.name, *item_ty)? {
                    Some(v) => out.push(Statement {
                        kind: StatementKind::Assign(
                            dst.clone(),
                            Rvalue::Cast(CastKind::Erase, Operand::Move(Place::local(v)), *to),
                        ),
                        source_info: info,
                    }),
                    None => out.push(st),
                }
                continue;
            }
            let (Operand::Move(src) | Operand::Copy(src)) = op else {
                out.push(st);
                continue;
            };
            let copy = matches!(op, Operand::Copy(_));
            let Some(v) = self.carried_value(fx, &mut out, src, copy, info)? else {
                out.push(st);
                continue;
            };
            out.push(Statement {
                kind: StatementKind::Assign(
                    dst.clone(),
                    Rvalue::Cast(CastKind::Erase, Operand::Move(Place::local(v)), *to),
                ),
                source_info: info,
            });
        }
        fx.body.blocks[bb.index()].statements = out;
        Ok(())
    }

    /// Each closure that reaches a bound resource and is passed to a
    /// native the runtime runs it from (`TaskGroup.spawn`, a sort's
    /// comparison, `get_or_init`): passed instead as its copy carrying the
    /// providers, since no call of its body is left to add them to
    /// (core semantics §14.9, B-2026-10-30-5).
    fn carry_native(&mut self, fx: &mut Fx, bb: BasicBlock, template: &str) -> Result<(), String> {
        let TerminatorKind::Call {
            func:
                Operand::Const(Const {
                    kind: ConstKind::FnDef(inst),
                    ..
                }),
            args,
            ..
        } = &fx.body.blocks[bb.index()].terminator.kind
        else {
            return Ok(());
        };
        // `with_provider` and a resource's own methods are rewritten below.
        let own = |n: &str| {
            n.starts_with("with_provider[")
                || n.split_once('.')
                    .is_some_and(|(r, _)| self.resources.contains_key(r))
        };
        // The library's own closures (a server's tasks) are left as they
        // are: an override that cannot serve them refuses the call whole
        // ([`Self::refuse_unsupported`]).
        if self.sigs.contains_key(&inst.name) || own(&inst.name) || self.sigs[template].library {
            return Ok(());
        }
        let (args, info) = (
            args.clone(),
            fx.body.blocks[bb.index()].terminator.source_info,
        );
        let mut out = std::mem::take(&mut fx.body.blocks[bb.index()].statements);
        let mut new_args = Vec::with_capacity(args.len());
        for a in args {
            let carried = match &a {
                Operand::Move(src) | Operand::Copy(src) => {
                    let copy = matches!(a, Operand::Copy(_));
                    self.carried_value(fx, &mut out, src, copy, info)?
                }
                Operand::Const(_) => None,
            };
            new_args.push(carried.map_or(a, |v| Operand::Move(Place::local(v))));
        }
        fx.body.blocks[bb.index()].statements = out;
        if let TerminatorKind::Call { args, .. } = &mut fx.body.blocks[bb.index()].terminator.kind {
            *args = new_args;
        }
        Ok(())
    }

    /// When `src` is a closure that reaches a bound resource: its copy
    /// carrying the providers, built into a new local by statements pushed
    /// to `out`, its captures moved (or copied) from `src`.
    /// When the function item `name` (of type `item_ty`) reaches a bound
    /// resource: a closure value of its copy carrying the providers, built
    /// into a new local by statements pushed to `out` (core semantics
    /// §14.3: taking it as a value captures the provider, B-2026-11-19-138).
    fn carried_item(
        &mut self,
        fx: &mut Fx,
        out: &mut Vec<Statement>,
        name: &str,
        item_ty: Ty,
    ) -> Result<Option<Local>, String> {
        if !self.sigs.contains_key(name) || self.sigs[name].library {
            return Ok(None);
        }
        let Some(needs) = self.needs.get(name) else {
            return Ok(None);
        };
        let bound: Vec<(Key, bool)> = self
            .reach(&fx.env, needs)
            .into_iter()
            .map(|(k, a)| (k, a == Access::Writes))
            .collect();
        if bound.is_empty() {
            return Ok(None);
        }
        let env = fx.env.clone();
        let (ty, _) = self.carry_request(name, item_ty, &env, &bound)?;
        let info = fx.body.locals[0].source_info;
        let mut ops = Vec::new();
        for (key, mutable) in &bound {
            let p = fx.hidden[key].clone();
            let pt = place_ty(fx.body, self.tys, &p)?.ty;
            let l = fx.temp(self.tys.tcx().reference(pt, *mutable));
            let kind = if *mutable {
                BorrowKind::Mut
            } else {
                BorrowKind::Shared
            };
            out.push(Statement {
                kind: StatementKind::Assign(Place::local(l), Rvalue::Ref(kind, p)),
                source_info: info,
            });
            ops.push(Operand::Move(Place::local(l)));
        }
        let v = fx.temp(ty);
        out.push(Statement {
            kind: StatementKind::Assign(
                Place::local(v),
                Rvalue::Aggregate(AggregateKind::Closure { ty }, ops),
            ),
            source_info: info,
        });
        Ok(Some(v))
    }

    fn carried_value(
        &mut self,
        fx: &mut Fx,
        out: &mut Vec<Statement>,
        src: &Place,
        copy: bool,
        info: SourceInfo,
    ) -> Result<Option<Local>, String> {
        let from = place_ty(fx.body, self.tys, src)?.ty;
        let Some((template, bound)) = self.carrying(fx, from) else {
            return Ok(None);
        };
        let env = fx.env.clone();
        let (ty, _) = self.carry_request(&template, from, &env, &bound)?;
        let SK::Closure { captures, .. } = self.tys.tcx().kind(from) else {
            unreachable!()
        };
        let mut ops: Vec<Operand> = self
            .tys
            .tcx()
            .list(captures)
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                let p = src.field(i as u32, t);
                if copy {
                    Operand::Copy(p)
                } else {
                    Operand::Move(p)
                }
            })
            .collect();
        for (key, mutable) in &bound {
            let p = fx.hidden[key].clone();
            let pt = place_ty(fx.body, self.tys, &p)?.ty;
            let l = fx.temp(self.tys.tcx().reference(pt, *mutable));
            let kind = if *mutable {
                BorrowKind::Mut
            } else {
                BorrowKind::Shared
            };
            out.push(Statement {
                kind: StatementKind::Assign(Place::local(l), Rvalue::Ref(kind, p)),
                source_info: info,
            });
            ops.push(Operand::Move(Place::local(l)));
        }
        let v = fx.temp(ty);
        out.push(Statement {
            kind: StatementKind::Assign(
                Place::local(v),
                Rvalue::Aggregate(AggregateKind::Closure { ty }, ops),
            ),
            source_info: info,
        });
        Ok(Some(v))
    }

    /// A function item made as a value that reaches a bound resource would
    /// have to carry its provider, which only a closure does so far
    /// ([`Self::carry_erased`]). A closure made as a value is called
    /// directly, or carries its providers once erased; one that would
    /// escape the providers is refused by `karac check` (§14.5).
    fn check_values(&self, fx: &Fx, bb: BasicBlock) -> Result<(), String> {
        let bound = |name: &str| {
            self.needs.get(name).and_then(|n| {
                n.keys()
                    .find(|r| !matches!(fx.env.get(*r), Some(Binding::Default(_))))
                    .cloned()
            })
        };
        let err = |r: String| {
            Err(format!(
                "in `{}`: a function used as a value that uses `{r}`'s provider is not \
                 lowered yet; call it from a closure (`|| f()`) instead",
                fx.body.instance.name
            ))
        };
        for st in &fx.body.blocks[bb.index()].statements {
            let StatementKind::Assign(_, rv) = &st.kind else {
                continue;
            };
            match rv {
                // A function item into a place of its own item type
                // (`let f = read_clk;`) is a name for it: a call of `f`,
                // and a generic callee given `f`, call `read_clk` directly,
                // with its hidden provider parameter (§14.3,
                // B-2026-11-19-105). Only a value erased to a function type
                // would have to carry the provider.
                Rvalue::Use(Operand::Const(Const {
                    kind: ConstKind::FnDef(_),
                    ..
                })) => {}
                Rvalue::Cast(
                    _,
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                    _,
                ) => {
                    if let Some(r) = bound(&inst.name) {
                        return err(r);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn fn_def(tys: &TyInterner, def: DefId, args: Vec<Ty>, name: String) -> Operand {
    Operand::Const(Const {
        ty: tys.unit(),
        kind: ConstKind::FnDef(InstanceId { def, args, name }),
    })
}

/// The name of a hidden provider parameter, before its resource's name.
pub const PROVIDER_PARAM: &str = "provider of ";

/// Is `d` a hidden provider parameter, the one [`Fx::add_params`] adds for
/// a resource?
pub fn is_provider_param(d: &LocalDecl) -> bool {
    matches!(&d.kind, LocalKind::Arg { name, .. } if name.starts_with(PROVIDER_PARAM))
}

impl Fx<'_> {
    /// Adds `params` after the body's own parameters, moving its other
    /// locals up.
    /// Makes `ty` the body's first parameter, an environment, moving every
    /// other local up.
    fn prepend_env(&mut self, ty: Ty) {
        let shift = |l: Local| if l.0 >= 1 { Local(l.0 + 1) } else { l };
        renumber(self.body, &shift);
        let info = self.body.locals[0].source_info;
        self.body.locals.insert(
            1,
            LocalDecl {
                ty,
                mutability: Mutability::Not,
                kind: LocalKind::Arg {
                    name: "env".to_string(),
                    node: NodeId::DUMMY,
                },
                source_info: info,
            },
        );
        self.body.arg_count += 1;
    }

    fn add_params(&mut self, params: &[(Key, Ty)]) {
        let n = self.body.arg_count as u32;
        let k = params.len() as u32;
        let shift = |l: Local| if l.0 > n { Local(l.0 + k) } else { l };
        renumber(self.body, &shift);
        let info = self.body.locals[0].source_info;
        for (i, ((r, b), t)) in params.iter().enumerate() {
            let l = Local(n + 1 + i as u32);
            self.body.locals.insert(
                l.index(),
                LocalDecl {
                    ty: *t,
                    mutability: Mutability::Not,
                    kind: LocalKind::Arg {
                        name: format!("{PROVIDER_PARAM}{r}"),
                        node: NodeId::DUMMY,
                    },
                    source_info: info,
                },
            );
            self.hidden
                .insert((r.clone(), *b), Place::local(l).project(ProjElem::Deref));
        }
        self.body.arg_count += params.len();
    }

    /// Where the provider `r` is bound to here is.
    fn src(&self, r: &str) -> Result<Place, String> {
        self.env
            .get(r)
            .and_then(|b| {
                self.hidden
                    .iter()
                    .find(|((n, bb), _)| n == r && bb == b)
                    .map(|(_, v)| v)
            })
            .cloned()
            .ok_or_else(|| {
                format!(
                    "providers: in `{}`, no provider of `{r}` is held",
                    self.body.instance.name
                )
            })
    }

    fn temp(&mut self, ty: Ty) -> Local {
        let info = self.body.locals[0].source_info;
        self.body.locals.push(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            kind: LocalKind::Temp,
            source_info: info,
        });
        Local(self.body.locals.len() as u32 - 1)
    }

    fn push(&mut self, bb: BasicBlock, kind: StatementKind) {
        let source_info = self.body.blocks[bb.index()].terminator.source_info;
        self.body.blocks[bb.index()]
            .statements
            .push(Statement { kind, source_info });
    }

    fn block(&mut self, kind: TerminatorKind, source_info: SourceInfo) -> BasicBlock {
        self.body.blocks.push(BasicBlockData {
            statements: Vec::new(),
            terminator: Terminator { kind, source_info },
        });
        BasicBlock(self.body.blocks.len() as u32 - 1)
    }

    /// A borrow of `p` in a new temporary, made at the end of `bb`.
    fn borrow(&mut self, bb: BasicBlock, p: Place, mutable: bool, tys: &TyInterner) -> Operand {
        let t = place_ty(self.body, tys, &p)
            .map(|t| t.ty)
            .unwrap_or_else(|_| tys.unit());
        let r = self.temp(tys.tcx().reference(t, mutable));
        let kind = if mutable {
            BorrowKind::Mut
        } else {
            BorrowKind::Shared
        };
        self.push(
            bb,
            StatementKind::Assign(Place::local(r), Rvalue::Ref(kind, p)),
        );
        Operand::Move(Place::local(r))
    }

    fn operand_ty(&self, o: &Operand, tys: &TyInterner) -> Result<Ty, String> {
        match o {
            Operand::Copy(p) | Operand::Move(p) => place_ty(self.body, tys, p).map(|t| t.ty),
            Operand::Const(c) => Ok(c.ty),
        }
    }
}

/// Renames every local of `body` by `f`.
fn renumber(body: &mut Body, f: &impl Fn(Local) -> Local) {
    let place = |p: &mut Place| {
        p.local = f(p.local);
        for e in &mut p.projection {
            if let ProjElem::Index(i) = e {
                *i = f(*i);
            }
        }
    };
    let operand = |o: &mut Operand| {
        if let Operand::Copy(p) | Operand::Move(p) = o {
            place(p);
        }
    };
    for bb in &mut body.blocks {
        for st in &mut bb.statements {
            match &mut st.kind {
                StatementKind::Assign(p, rv) => {
                    place(p);
                    match rv {
                        Rvalue::Use(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) => {
                            operand(o)
                        }
                        Rvalue::BinaryOp(_, a, b) | Rvalue::CheckedBinaryOp(_, a, b) => {
                            operand(a);
                            operand(b);
                        }
                        Rvalue::Aggregate(_, ops) => ops.iter_mut().for_each(operand),
                        Rvalue::Ref(_, p)
                        | Rvalue::Retain(p)
                        | Rvalue::Discriminant(p)
                        | Rvalue::Len(p) => place(p),
                        Rvalue::NullaryOp(..) => {}
                    }
                }
                StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => *l = f(*l),
                StatementKind::SetDiscriminant(p, _) | StatementKind::FreeBox(p) => place(p),
                StatementKind::BorrowFlag(op) => match op {
                    FlagOp::Acquire { place: p, .. } | FlagOp::Check { place: p, .. } => place(p),
                    FlagOp::Release { .. } => {}
                },
                StatementKind::Nop => {}
            }
        }
        match &mut bb.terminator.kind {
            TerminatorKind::SwitchInt { discr, .. } => operand(discr),
            TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } => {
                operand(func);
                args.iter_mut().for_each(operand);
                place(destination);
            }
            TerminatorKind::Drop { place: p, .. } => place(p),
            TerminatorKind::Goto { .. }
            | TerminatorKind::Return
            | TerminatorKind::Abort { .. }
            | TerminatorKind::Unreachable => {}
        }
    }
    for (p, l) in &mut body.drop_flags {
        place(p);
        *l = f(*l);
    }
    for p in &mut body.provided {
        p.local = f(p.local);
    }
    for (l, _) in &mut body.fn_value_effects {
        *l = f(*l);
    }
}
