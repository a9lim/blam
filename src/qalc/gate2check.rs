//! Finite, executable checks for the structurally admitted Gate-2 compiler
//! sector.  The cap-free syntax walk owns admission; this module is the
//! independent complete-carrier audit oracle used by the differential tests.

use super::fasthash::{HashMap, HashSet};

#[cfg(test)]
use super::compiler::compiler_certificate;
use super::compiler::{
    recognized_certificate, recognized_metadata, Circuit, CompileError, Compiled,
};
use super::mark::{
    rs_is_canonical, Alpha, CDescriptor, CGam, Frame, FrameDescriptor, KdKey, KsHead, LogEntry, Lp,
    RetainCargo, TapeEntry,
};
use super::readback::{nf_carrier_and_columns_with, nf_gram_from_carrier, MachineKind, NfError};
use super::state::{Nf, NfState, NfTerminal, RunCore, Vert};
use super::term::{binder_path, level, subterm, Dir, GateName, Term};
use super::wire::CertEntries;

/// A compiler image admitted without carrier discovery or a state cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructuralAdmission {
    circuit: Circuit,
    certificate: CertEntries,
}

impl StructuralAdmission {
    pub fn circuit(&self) -> &Circuit {
        &self.circuit
    }

    pub fn certificate(&self) -> &CertEntries {
        &self.certificate
    }
}

/// Recognize and admit only the compiler grammar.  `Ok(None)` is an ordinary
/// non-image; the total public selector then tries Gate-1 admission and
/// finally the conservative fallback.
pub fn structural_admission(term: &Term) -> Result<Option<StructuralAdmission>, CompileError> {
    let Some((circuit, certificate)) = recognized_certificate(term)? else {
        return Ok(None);
    };
    Ok(Some(StructuralAdmission {
        circuit,
        certificate,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShadowViolation {
    Image,
    Grammar,
    Level,
    DuplicateFrame,
    FrameOrder,
    BitConflict,
    LiveVirtualFrame,
    LiveVirtualTicket,
    Lifecycle,
    StagePosition,
    ProbeBalance,
    RootDelimiter,
    StorageExclusivity,
    DuplicateTicket,
}

fn path_prefix(path: &[Dir], prefix: &[Dir]) -> bool {
    path.len() >= prefix.len() && path[..prefix.len()] == *prefix
}

fn lp_ok(term: &Term, lp: &Lp, compiler_owned: bool) -> bool {
    if !matches!(subterm(term, &lp.occ), Some(Term::Var(_))) {
        return false;
    }
    let Some(binder) = binder_path(term, &lp.occ) else {
        return false;
    };
    let Some(required) = level(&lp.occ).checked_sub(level(&binder)) else {
        return false;
    };
    if (compiler_owned && lp.slice.len() > required)
        || (!compiler_owned && lp.slice.len() != required)
    {
        return false;
    }
    lp.slice.iter().all(|e| log_ok(term, e, true))
}

fn cgam_ok(term: &Term, g: &CGam) -> bool {
    let Ok((first, second, continuation)) = super::shadow::c_arguments(term, &g.occurrence) else {
        return false;
    };
    lp_ok(term, &g.invoked, true)
        && g.occurrence == g.invoked.occ
        && g.first == first
        && g.second == second
        && g.continuation == continuation
}

fn alpha_ok(term: &Term, a: &Alpha) -> bool {
    a.bit <= 1 && lp_ok(term, &a.instance, true)
}

fn log_ok(term: &Term, e: &LogEntry, compiler_owned: bool) -> bool {
    match e {
        LogEntry::Lp(lp) => lp_ok(term, lp, compiler_owned),
        LogEntry::Gam(g) => matches!(g, GateName::H | GateName::T),
        LogEntry::Cgam(g) => cgam_ok(term, g),
        LogEntry::Alpha(a) => alpha_ok(term, a),
        LogEntry::Rbl(_) => true,
    }
}

fn cargo_ok(term: &Term, cargo: &RetainCargo) -> bool {
    match cargo {
        RetainCargo::Lp(lp) => lp_ok(term, lp, true),
        RetainCargo::Alpha(a) => alpha_ok(term, a),
    }
}

fn tape_ok(term: &Term, e: &TapeEntry) -> bool {
    match e {
        TapeEntry::Bullet
        | TapeEntry::BulletBa
        | TapeEntry::Rho
        | TapeEntry::Rb(_)
        | TapeEntry::Rbl(_) => true,
        TapeEntry::Lp(lp) => lp_ok(term, lp, true),
        TapeEntry::Gam(g) | TapeEntry::Mu(g) => matches!(g, GateName::H | GateName::T),
        TapeEntry::Cgam(g) => cgam_ok(term, g),
        TapeEntry::Cmu { invoked, .. } => lp_ok(term, invoked, true),
        TapeEntry::Ans(g, bit) => matches!(g, GateName::H | GateName::T) && *bit <= 1,
        TapeEntry::Alpha(a) => alpha_ok(term, a),
    }
}

fn descriptor_ok(term: &Term, d: &CDescriptor) -> bool {
    match d {
        CDescriptor::Alpha { instance, .. } => lp_ok(term, instance, true),
        CDescriptor::Logged(cargo) => cargo_ok(term, cargo),
    }
}

fn frame_descriptors_ok(term: &Term, fs: &[FrameDescriptor]) -> bool {
    fs.iter().all(|f| lp_ok(term, &f.instance, true))
}

fn storage_ok(term: &Term, e: &KsHead) -> bool {
    match e {
        KsHead::Decode { gate, instance } | KsHead::Suppressed { gate, instance } => {
            gate.source().is_some() && lp_ok(term, instance, true)
        }
        KsHead::DeadBundle(keys) => keys.iter().all(|k| lp_ok(term, &k.instance, true)),
        KsHead::RetainWhole(cargo) => cargo_ok(term, cargo),
        KsHead::CnotPark {
            invoked,
            bit,
            descriptor,
            frames,
            occurrence,
            continuation,
        } => {
            let Ok((_, _, wanted)) = super::shadow::c_arguments(term, occurrence) else {
                return false;
            };
            lp_ok(term, invoked, true)
                && invoked.occ == *occurrence
                && *bit <= 1
                && descriptor_ok(term, descriptor)
                && frame_descriptors_ok(term, frames)
                && *continuation == wanted
        }
        KsHead::CnotHistory {
            invoked,
            first,
            first_frames,
            second,
            second_frames,
            occurrence,
            continuation,
        } => {
            let Ok((_, _, wanted)) = super::shadow::c_arguments(term, occurrence) else {
                return false;
            };
            lp_ok(term, invoked, true)
                && invoked.occ == *occurrence
                && descriptor_ok(term, first)
                && descriptor_ok(term, second)
                && frame_descriptors_ok(term, first_frames)
                && frame_descriptors_ok(term, second_frames)
                && *continuation == wanted
        }
        KsHead::CnotDead {
            invoked, logged, ..
        } => lp_ok(term, invoked, true) && lp_ok(term, logged, true),
        KsHead::CnotQuery {
            invoked, logged, ..
        } => lp_ok(term, invoked, true) && lp_ok(term, logged, true),
        KsHead::CnotStage(_) => true,
    }
}

fn add_alpha_bits_log(e: &LogEntry, bits: &mut HashMap<KdKey, u8>) {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match e {
            LogEntry::Alpha(a) => {
                *bits
                    .entry(KdKey {
                        gate: a.gate,
                        instance: maybe_project_lp(&a.instance),
                    })
                    .or_default() |= 1u8 << a.bit;
            }
            LogEntry::Lp(lp) => stack.extend(lp.slice.iter()),
            _ => {}
        }
    }
}

fn add_alpha_bits_tape(e: &TapeEntry, bits: &mut HashMap<KdKey, u8>) {
    match e {
        TapeEntry::Alpha(a) => {
            *bits
                .entry(KdKey {
                    gate: a.gate,
                    instance: maybe_project_lp(&a.instance),
                })
                .or_default() |= 1u8 << a.bit;
        }
        TapeEntry::Lp(lp) => {
            for e in &lp.slice {
                add_alpha_bits_log(e, bits);
            }
        }
        _ => {}
    }
}

fn add_live_keys_log(e: &LogEntry, out: &mut HashSet<KdKey>) {
    let mut stack = vec![e];
    while let Some(e) = stack.pop() {
        match e {
            LogEntry::Alpha(a) => {
                out.insert(KdKey {
                    gate: a.gate,
                    instance: maybe_project_lp(&a.instance),
                });
            }
            LogEntry::Lp(lp) => stack.extend(lp.slice.iter()),
            _ => {}
        }
    }
}

fn add_live_keys_tape(e: &TapeEntry, out: &mut HashSet<KdKey>) {
    match e {
        TapeEntry::Alpha(a) => {
            out.insert(KdKey {
                gate: a.gate,
                instance: maybe_project_lp(&a.instance),
            });
        }
        TapeEntry::Lp(lp) => {
            for e in &lp.slice {
                add_live_keys_log(e, out);
            }
        }
        _ => {}
    }
}

fn add_live_keys_cargo(c: &RetainCargo, out: &mut HashSet<KdKey>) {
    match c {
        RetainCargo::Alpha(a) => {
            out.insert(KdKey {
                gate: a.gate,
                instance: maybe_project_lp(&a.instance),
            });
        }
        RetainCargo::Lp(lp) => {
            for e in &lp.slice {
                add_live_keys_log(e, out);
            }
        }
    }
}

fn log_has_rbl(root: &LogEntry) -> bool {
    match root {
        LogEntry::Rbl(_) => true,
        LogEntry::Lp(lp) => lp_has_rbl(lp),
        LogEntry::Alpha(a) => lp_has_rbl(&a.instance),
        LogEntry::Cgam(g) => lp_has_rbl(&g.invoked),
        LogEntry::Gam(_) => false,
    }
}

fn lp_has_rbl(lp: &Lp) -> bool {
    lp.slice.iter().any(log_has_rbl)
}

#[inline]
fn maybe_project_lp(lp: &Lp) -> Lp {
    if lp_has_rbl(lp) {
        project_lp(lp)
    } else {
        lp.clone()
    }
}

fn bitfree_keys(ks: &[KsHead]) -> HashSet<KdKey> {
    let mut out = HashSet::default();
    for e in ks {
        match e {
            KsHead::Decode { gate, instance } => {
                out.insert(KdKey {
                    gate: *gate,
                    instance: maybe_project_lp(instance),
                });
            }
            KsHead::DeadBundle(keys) => {
                for k in keys {
                    out.insert(KdKey {
                        gate: k.gate,
                        instance: maybe_project_lp(&k.instance),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Check the honest compiler-indexed replacement for Gate 1's raw logged-
/// position equation.  Terminal states are outside the running grammar.
pub fn shadow_wf(compiled: &Compiled, state: &NfState) -> Vec<ShadowViolation> {
    if recognized_metadata(&compiled.term).as_ref() != Some(compiled) {
        return vec![ShadowViolation::Image];
    }
    shadow_wf_image_checked(compiled, state)
}

/// Count gammas on an unprojected log entry (`Rbl` projects to `Gam(H)`).
fn gamma_count_log_raw(root: &LogEntry) -> usize {
    let mut stack = vec![root];
    let mut count = 0;
    while let Some(e) = stack.pop() {
        match e {
            LogEntry::Gam(_) | LogEntry::Cgam(_) | LogEntry::Rbl(_) => count += 1,
            LogEntry::Lp(lp) => stack.extend(lp.slice.iter()),
            LogEntry::Alpha(a) => stack.extend(a.instance.slice.iter()),
        }
    }
    count
}

fn gamma_count_tape_raw(entry: &TapeEntry) -> usize {
    match entry {
        TapeEntry::Gam(_) | TapeEntry::Cgam(_) | TapeEntry::Rbl(_) => 1,
        TapeEntry::Lp(lp) => lp.slice.iter().map(gamma_count_log_raw).sum(),
        _ => 0,
    }
}

fn gamma_count_storage_raw(head: &KsHead) -> usize {
    match head {
        KsHead::RetainWhole(RetainCargo::Lp(lp)) => lp.slice.iter().map(gamma_count_log_raw).sum(),
        _ => 0,
    }
}

/// Cached per-`Shared<Vec<KsHead>>` properties for `validate` over a carrier.
struct KsSummary {
    all_ok: bool,
    lifecycle_bad: bool,
    stage_bad: bool,
    gamma_count: usize,
    burial: HashSet<KdKey>,
    bitfree: HashSet<KdKey>,
    cnot_continuations: Vec<Vec<Dir>>,
}

/// Cached per-`Shared<Vec<Frame>>` properties for `validate` over a carrier.
struct RsSummary {
    all_ok: bool,
    duplicate_frame: bool,
    frame_order_bad: bool,
    keys: HashSet<KdKey>,
    bits: HashMap<KdKey, u8>,
}

struct WfCache {
    ks: HashMap<usize, KsSummary>,
    rs: HashMap<usize, RsSummary>,
}

impl WfCache {
    fn new() -> Self {
        Self {
            ks: HashMap::default(),
            rs: HashMap::default(),
        }
    }

    fn get_ks<'a>(
        map: &'a mut HashMap<usize, KsSummary>,
        term: &Term,
        ks: &super::shared::Shared<Vec<KsHead>>,
    ) -> &'a KsSummary {
        let ptr = ks.as_ptr() as usize;
        map.entry(ptr).or_insert_with(|| {
            let all_ok = ks.iter().all(|e| storage_ok(term, e));
            let mut lifecycle: HashMap<Lp, usize> = HashMap::default();
            let mut cnot_continuations = Vec::new();
            let mut burial = HashSet::default();
            let mut gamma_count = 0usize;
            for e in ks.iter() {
                gamma_count += gamma_count_storage_raw(e);
                match e {
                    KsHead::CnotPark { invoked, .. } => {
                        *lifecycle.entry(maybe_project_lp(invoked)).or_default() += 1;
                    }
                    KsHead::CnotHistory {
                        invoked,
                        continuation,
                        ..
                    } => {
                        *lifecycle.entry(maybe_project_lp(invoked)).or_default() += 1;
                        cnot_continuations.push(continuation.clone());
                    }
                    KsHead::RetainWhole(c) => add_live_keys_cargo(c, &mut burial),
                    _ => {}
                }
            }
            let lifecycle_bad = lifecycle.values().any(|&n| n > 1);
            let stage_bad = ks.iter().skip(1).any(|e| matches!(e, KsHead::CnotStage(_)));
            let bitfree = bitfree_keys(ks);
            KsSummary {
                all_ok,
                lifecycle_bad,
                stage_bad,
                gamma_count,
                burial,
                bitfree,
                cnot_continuations,
            }
        })
    }

    fn get_rs<'a>(
        map: &'a mut HashMap<usize, RsSummary>,
        term: &Term,
        rs: &super::shared::Shared<Vec<Frame>>,
    ) -> &'a RsSummary {
        let ptr = rs.as_ptr() as usize;
        map.entry(ptr).or_insert_with(|| {
            let all_ok = rs
                .iter()
                .all(|f| f.bit <= 1 && lp_ok(term, &f.instance, true));
            let mut keys = HashSet::default();
            let mut duplicate_frame = false;
            let mut bits: HashMap<KdKey, u8> = HashMap::default();
            for f in rs.iter() {
                let k = KdKey {
                    gate: f.gate,
                    instance: maybe_project_lp(&f.instance),
                };
                *bits.entry(k.clone()).or_default() |= 1u8 << f.bit;
                if !keys.insert(k) {
                    duplicate_frame = true;
                }
            }
            let proj_rs: Vec<Frame> = rs.iter().map(project_frame).collect();
            let frame_order_bad = !rs_is_canonical(rs) || !rs_is_canonical(&proj_rs);
            RsSummary {
                all_ok,
                duplicate_frame,
                frame_order_bad,
                keys,
                bits,
            }
        })
    }

    fn get_rs_ks<'a>(
        &'a mut self,
        term: &Term,
        rs: &super::shared::Shared<Vec<Frame>>,
        ks: &super::shared::Shared<Vec<KsHead>>,
    ) -> (&'a RsSummary, &'a KsSummary) {
        (
            Self::get_rs(&mut self.rs, term, rs),
            Self::get_ks(&mut self.ks, term, ks),
        )
    }
}

fn shadow_wf_image_checked(compiled: &Compiled, state: &NfState) -> Vec<ShadowViolation> {
    let mut cache = WfCache::new();
    shadow_wf_image_checked_cached(compiled, state, &mut cache)
}

fn shadow_wf_image_checked_cached(
    compiled: &Compiled,
    state: &NfState,
    cache: &mut WfCache,
) -> Vec<ShadowViolation> {
    let NfState::Run(run) = state else {
        return Vec::new();
    };
    let token = &run.token;
    let (rs_info, ks_info) = cache.get_rs_ks(&compiled.term, &token.rs, &token.ks);
    if subterm(&compiled.term, &token.path).is_none()
        || !rs_info.all_ok
        || !ks_info.all_ok
        || token.vb.is_some_and(|v| v.bit > 1 || v.k > 2)
        || token.log.iter().any(|e| !log_ok(&compiled.term, e, true))
        || token.tape.iter().any(|e| !tape_ok(&compiled.term, e))
    {
        return vec![ShadowViolation::Grammar];
    }

    let mut bad = Vec::new();
    let active = ks_info
        .cnot_continuations
        .iter()
        .filter(|cont| path_prefix(&token.path, cont))
        .count();
    let defect = level(&token.path) as isize - token.log.len() as isize;
    if defect < 0 || defect as usize > active {
        bad.push(ShadowViolation::Level);
    }

    if rs_info.duplicate_frame {
        bad.push(ShadowViolation::DuplicateFrame);
    }
    if rs_info.frame_order_bad {
        bad.push(ShadowViolation::FrameOrder);
    }

    let mut bits = rs_info.bits.clone();
    for e in &token.log {
        add_alpha_bits_log(e, &mut bits);
    }
    for e in &token.tape {
        add_alpha_bits_tape(e, &mut bits);
    }
    if bits.values().any(|&mask| mask.count_ones() > 1) {
        bad.push(ShadowViolation::BitConflict);
    }

    if let (Some(vb), Some(LogEntry::Lp(lp))) = (token.vb, token.log.first()) {
        let key = KdKey {
            gate: vb.gate,
            instance: maybe_project_lp(lp),
        };
        if rs_info.keys.contains(&key) {
            bad.push(ShadowViolation::LiveVirtualFrame);
        }
        let mut live = HashSet::default();
        for e in &token.log {
            add_live_keys_log(e, &mut live);
        }
        for e in &token.tape {
            add_live_keys_tape(e, &mut live);
        }
        if live.contains(&key) {
            bad.push(ShadowViolation::LiveVirtualTicket);
        }
    }

    if ks_info.lifecycle_bad {
        bad.push(ShadowViolation::Lifecycle);
    }
    if ks_info.stage_bad {
        bad.push(ShadowViolation::StagePosition);
    }

    // SW5 directly on the unprojected token: deep RBL entries count as gamma
    // and non-root RB delimiters count as mu.
    let gammas: usize = token.log.iter().map(gamma_count_log_raw).sum::<usize>()
        + token.tape.iter().map(gamma_count_tape_raw).sum::<usize>()
        + ks_info.gamma_count;
    let mut mus = 0usize;
    let mut answers = 0usize;
    let mut rho_count = 0usize;
    let mut root_rb_count = 0usize;
    for e in &token.tape {
        match e {
            TapeEntry::Mu(_) | TapeEntry::Cmu { .. } => mus += 1,
            TapeEntry::Rb(r) => {
                if r.output.is_empty() && r.code.is_empty() {
                    root_rb_count += 1;
                } else {
                    mus += 1;
                }
            }
            TapeEntry::Ans(_, _) => answers += 1,
            TapeEntry::Rho => rho_count += 1,
            _ => {}
        }
    }
    if gammas != mus + answers {
        bad.push(ShadowViolation::ProbeBalance);
    }
    if rho_count != 0
        || root_rb_count != 1
        || !matches!(token.tape.last(), Some(TapeEntry::Rb(r)) if r.output.is_empty() && r.code.is_empty())
    {
        bad.push(ShadowViolation::RootDelimiter);
    }

    let mut exclusive_bad = false;
    if !ks_info.bitfree.is_empty() {
        let mut answerable = rs_info.keys.clone();
        for e in &token.log {
            add_live_keys_log(e, &mut answerable);
        }
        for e in &token.tape {
            add_live_keys_tape(e, &mut answerable);
        }
        if answerable.iter().any(|k| ks_info.bitfree.contains(k))
            || ks_info.burial.iter().any(|k| ks_info.bitfree.contains(k))
        {
            exclusive_bad = true;
        }
    }
    if exclusive_bad {
        bad.push(ShadowViolation::StorageExclusivity);
    }

    let mut tickets: HashMap<KdKey, usize> = HashMap::default();
    let mut live_buf: HashSet<KdKey> = HashSet::default();
    for e in &token.log {
        live_buf.clear();
        add_live_keys_log(e, &mut live_buf);
        for key in live_buf.drain() {
            *tickets.entry(key).or_default() += 1;
        }
    }
    for e in &token.tape {
        live_buf.clear();
        add_live_keys_tape(e, &mut live_buf);
        for key in live_buf.drain() {
            *tickets.entry(key).or_default() += 1;
        }
    }
    if tickets.values().any(|&n| n > 1) {
        bad.push(ShadowViolation::DuplicateTicket);
    }
    bad
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Arrival {
    slot: u8,
    cargo: RetainCargo,
    tail: Vec<TapeEntry>,
    log: Vec<LogEntry>,
    frames: Vec<Frame>,
    storage: Vec<KsHead>,
}

fn project_lp(lp: &Lp) -> Lp {
    Lp::new(lp.occ.clone(), lp.slice.iter().map(project_log).collect())
}

fn project_key(key: &KdKey) -> KdKey {
    KdKey {
        gate: key.gate,
        instance: project_lp(&key.instance),
    }
}

fn project_alpha(a: &Alpha) -> Alpha {
    Alpha {
        gate: a.gate,
        instance: project_lp(&a.instance),
        bit: a.bit,
        epoch: a.epoch.clone(),
    }
}

fn project_cgam(g: &CGam) -> CGam {
    CGam {
        port: g.port,
        invoked: project_lp(&g.invoked),
        occurrence: g.occurrence.clone(),
        first: g.first.clone(),
        second: g.second.clone(),
        continuation: g.continuation.clone(),
    }
}

fn project_log(e: &LogEntry) -> LogEntry {
    match e {
        LogEntry::Lp(lp) => LogEntry::Lp(project_lp(lp)),
        LogEntry::Gam(g) => LogEntry::Gam(*g),
        LogEntry::Cgam(g) => LogEntry::Cgam(project_cgam(g).into()),
        LogEntry::Alpha(a) => LogEntry::Alpha(project_alpha(a).into()),
        LogEntry::Rbl(_) => LogEntry::Gam(GateName::H),
    }
}

fn project_cargo(c: &RetainCargo) -> RetainCargo {
    match c {
        RetainCargo::Lp(lp) => RetainCargo::Lp(project_lp(lp)),
        RetainCargo::Alpha(a) => RetainCargo::Alpha(project_alpha(a)),
    }
}

fn project_tape(e: &TapeEntry) -> TapeEntry {
    match e {
        TapeEntry::BulletBa => TapeEntry::Bullet,
        TapeEntry::Rb(r) if r.output.is_empty() && r.code.is_empty() => TapeEntry::Rho,
        TapeEntry::Rb(_) => TapeEntry::Mu(GateName::H),
        TapeEntry::Rbl(_) => TapeEntry::Gam(GateName::H),
        TapeEntry::Lp(lp) => TapeEntry::Lp(project_lp(lp)),
        TapeEntry::Alpha(a) => TapeEntry::Alpha(project_alpha(a).into()),
        TapeEntry::Cgam(g) => TapeEntry::Cgam(project_cgam(g).into()),
        TapeEntry::Cmu { port, invoked } => TapeEntry::Cmu {
            port: *port,
            invoked: project_lp(invoked),
        },
        _ => e.clone(),
    }
}

fn project_frame(f: &Frame) -> Frame {
    Frame {
        gate: f.gate,
        instance: project_lp(&f.instance),
        bit: f.bit,
        epoch: f.epoch.clone(),
    }
}

fn project_descriptor(d: &CDescriptor) -> CDescriptor {
    match d {
        CDescriptor::Alpha {
            gate,
            instance,
            epoch,
        } => CDescriptor::Alpha {
            gate: *gate,
            instance: project_lp(instance),
            epoch: epoch.clone(),
        },
        CDescriptor::Logged(c) => CDescriptor::Logged(project_cargo(c)),
    }
}

fn project_frames(fs: &[FrameDescriptor]) -> Vec<FrameDescriptor> {
    fs.iter()
        .map(|f| FrameDescriptor {
            gate: f.gate,
            instance: project_lp(&f.instance),
            epoch: f.epoch.clone(),
        })
        .collect()
}

fn project_storage(e: &KsHead) -> KsHead {
    match e {
        KsHead::Decode { gate, instance } => KsHead::Decode {
            gate: *gate,
            instance: project_lp(instance),
        },
        KsHead::DeadBundle(keys) => KsHead::DeadBundle(
            keys.iter()
                .map(|k| KdKey {
                    gate: k.gate,
                    instance: project_lp(&k.instance),
                })
                .collect(),
        ),
        KsHead::Suppressed { gate, instance } => KsHead::Suppressed {
            gate: *gate,
            instance: project_lp(instance),
        },
        KsHead::RetainWhole(c) => KsHead::RetainWhole(project_cargo(c)),
        KsHead::CnotPark {
            invoked,
            bit,
            descriptor,
            frames,
            occurrence,
            continuation,
        } => KsHead::CnotPark {
            invoked: project_lp(invoked),
            bit: *bit,
            descriptor: project_descriptor(descriptor),
            frames: project_frames(frames),
            occurrence: occurrence.clone(),
            continuation: continuation.clone(),
        },
        KsHead::CnotHistory {
            invoked,
            first,
            first_frames,
            second,
            second_frames,
            occurrence,
            continuation,
        } => KsHead::CnotHistory {
            invoked: project_lp(invoked),
            first: project_descriptor(first),
            first_frames: project_frames(first_frames),
            second: project_descriptor(second),
            second_frames: project_frames(second_frames),
            occurrence: occurrence.clone(),
            continuation: continuation.clone(),
        },
        KsHead::CnotDead {
            port,
            invoked,
            epoch,
            logged,
            answered,
        } => KsHead::CnotDead {
            port: *port,
            invoked: project_lp(invoked),
            epoch: epoch.clone(),
            logged: project_lp(logged),
            answered: *answered,
        },
        KsHead::CnotQuery {
            port,
            invoked,
            logged,
        } => KsHead::CnotQuery {
            port: *port,
            invoked: project_lp(invoked),
            logged: project_lp(logged),
        },
        KsHead::CnotStage(s) => KsHead::CnotStage(*s),
    }
}

fn projected_core(c: &RunCore) -> RunCore {
    RunCore {
        path: c.path.clone(),
        d: c.d,
        log: c.log.iter().map(project_log).collect(),
        tape: c.tape.iter().map(project_tape).collect(),
        vb: c.vb,
        rs: c.rs.iter().map(project_frame).collect(),
        ks: c.ks.iter().map(project_storage).collect(),
    }
}

fn arrival(c: &RunCore) -> Option<(u8, RetainCargo, Vec<TapeEntry>)> {
    fn cargo(e: &TapeEntry) -> Option<RetainCargo> {
        match e {
            TapeEntry::Lp(lp) => Some(RetainCargo::Lp(lp.clone())),
            TapeEntry::Alpha(a) => Some(RetainCargo::Alpha((**a).clone())),
            _ => None,
        }
    }
    match c.tape.as_slice() {
        [head, TapeEntry::Mu(_) | TapeEntry::Cmu { .. }, tail @ ..] => {
            Some((0, cargo(head)?, tail.to_vec()))
        }
        [TapeEntry::Bullet, head, TapeEntry::Mu(_) | TapeEntry::Cmu { .. }, tail @ ..] => {
            Some((1, cargo(head)?, tail.to_vec()))
        }
        _ => None,
    }
}

fn gam_free(c: &RetainCargo) -> bool {
    let RetainCargo::Lp(lp) = c else {
        return true;
    };
    let mut stack: Vec<&LogEntry> = lp.slice.iter().collect();
    while let Some(e) = stack.pop() {
        match e {
            LogEntry::Gam(_) | LogEntry::Cgam(_) => return false,
            LogEntry::Lp(lp) => stack.extend(lp.slice.iter()),
            _ => {}
        }
    }
    true
}

fn live_keys_cargo(c: &RetainCargo) -> HashSet<KdKey> {
    let mut out = HashSet::default();
    add_live_keys_cargo(c, &mut out);
    out
}

fn erased_keys(a: &Arrival, popped: &[Frame], retained: &[Frame]) -> HashSet<KdKey> {
    let mut out = live_keys_cargo(&a.cargo);
    out.extend(popped.iter().map(|f| KdKey {
        gate: f.gate,
        instance: f.instance.clone(),
    }));
    for f in retained {
        out.remove(&KdKey {
            gate: f.gate,
            instance: f.instance.clone(),
        });
    }
    for e in &a.storage {
        if let KsHead::RetainWhole(c) = e {
            for key in live_keys_cargo(c) {
                out.remove(&key);
            }
        }
    }
    for e in &a.tail {
        let mut live = HashSet::default();
        add_live_keys_tape(e, &mut live);
        for key in live {
            out.remove(&key);
        }
    }
    for e in &a.log {
        let mut live = HashSet::default();
        add_live_keys_log(e, &mut live);
        for key in live {
            out.remove(&key);
        }
    }
    out
}

fn transparent(arrivals: &[Arrival], popkeys: &[KdKey]) -> bool {
    type FibreKey = (u8, Vec<TapeEntry>, Vec<LogEntry>, Vec<KsHead>, Vec<Frame>);
    type FibreValue = (RetainCargo, Vec<Frame>);
    type BundleKey = (Vec<TapeEntry>, Vec<LogEntry>, Vec<KsHead>, Vec<Frame>);
    let popset: HashSet<KdKey> = popkeys.iter().cloned().collect();
    let mut has_data = false;
    let mut fibres: HashMap<FibreKey, FibreValue> = HashMap::default();
    let mut bundles: HashMap<BundleKey, HashMap<u8, HashSet<KdKey>>> = HashMap::default();
    for a in arrivals {
        if !gam_free(&a.cargo) {
            return false;
        }
        let (popped, retained): (Vec<_>, Vec<_>) = a.frames.iter().cloned().partition(|f| {
            popset.contains(&KdKey {
                gate: f.gate,
                instance: f.instance.clone(),
            })
        });
        if popped.iter().any(|f| f.bit != a.slot) {
            return false;
        }
        let mut bits: HashMap<KdKey, u8> = HashMap::default();
        match &a.cargo {
            RetainCargo::Alpha(alpha) => {
                *bits
                    .entry(KdKey {
                        gate: alpha.gate,
                        instance: alpha.instance.clone(),
                    })
                    .or_default() |= 1u8 << alpha.bit;
            }
            RetainCargo::Lp(lp) => {
                for e in &lp.slice {
                    add_alpha_bits_log(e, &mut bits);
                }
            }
        }
        for f in &a.frames {
            *bits
                .entry(KdKey {
                    gate: f.gate,
                    instance: f.instance.clone(),
                })
                .or_default() |= 1u8 << f.bit;
        }
        if bits.values().any(|&v| v.count_ones() > 1) {
            return false;
        }
        if !popped.is_empty()
            || !matches!(&a.cargo, RetainCargo::Alpha(alpha) if alpha.bit == a.slot)
        {
            has_data = true;
        }
        let fkey = (
            a.slot,
            a.tail.clone(),
            a.log.clone(),
            a.storage.clone(),
            retained.clone(),
        );
        let fvalue = (a.cargo.clone(), popped.clone());
        if fibres
            .insert(fkey, fvalue.clone())
            .is_some_and(|v| v != fvalue)
        {
            return false;
        }
        bundles
            .entry((
                a.tail.clone(),
                a.log.clone(),
                a.storage.clone(),
                retained.clone(),
            ))
            .or_default()
            .insert(a.slot, erased_keys(a, &popped, &retained));
    }
    if bundles
        .values()
        .any(|slots| matches!((slots.get(&0), slots.get(&1)), (Some(a), Some(b)) if a != b))
    {
        return false;
    }
    has_data
}

fn closed_nf(n: &Nf, depth: u64) -> bool {
    match n {
        Nf::Hole { .. } => false,
        Nf::Var(i) => *i >= 1 && *i <= depth,
        Nf::Lam(body) => closed_nf(body, depth + 1),
        Nf::Gate(g) => matches!(g, GateName::H | GateName::T),
        Nf::App(f, a) => {
            if matches!(f.as_ref(), Nf::Lam(_)) {
                return false;
            }
            if matches!(f.as_ref(), Nf::Gate(_)) {
                return neutral_headed(a, depth) && closed_nf(a, depth);
            }
            closed_nf(f, depth) && closed_nf(a, depth)
        }
    }
}

fn neutral_headed(n: &Nf, depth: u64) -> bool {
    match n {
        Nf::Var(i) => *i >= 1 && *i <= depth,
        Nf::App(f, a) => neutral_headed(f, depth) && closed_nf(a, depth),
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditReport {
    pub certified: bool,
    pub basis: usize,
    pub certificate_positions: usize,
    pub wf_violations: usize,
    pub transparency_violations: usize,
    pub vacuous_positions: usize,
    pub vacuous_keys: usize,
    pub range_violations: usize,
    pub adapter_errors: usize,
    pub error_terminals: usize,
    pub output_violations: usize,
    pub nonunit: usize,
    pub nonorthogonal: usize,
}

/// Complete finite audit of one compiler image.  Success is evidence, not the
/// admission rule: `structural_admission` is deliberately cap-free.
pub fn validate(
    compiled: &Compiled,
    certificate: &CertEntries,
    state_cap: usize,
) -> Result<AuditReport, NfError> {
    let image_ok = recognized_metadata(&compiled.term).as_ref() == Some(compiled);
    let carrier = nf_carrier_and_columns_with(
        MachineKind::Gate2,
        &compiled.term,
        Some(certificate),
        2,
        state_cap,
    )?;
    let gram = nf_gram_from_carrier(&carrier)?;
    let mut arrivals: HashMap<Vec<Dir>, Vec<Arrival>> = HashMap::default();
    for state in &carrier.order {
        let NfState::Run(run) = state else {
            continue;
        };
        let tok = &run.token;
        // Guard on the raw token before projecting: `Rbl` projects to `Gam`.
        if tok.vb.is_none()
            && tok.path.last() == Some(&Dir::A)
            && tok.d == Vert::U
            && matches!(
                tok.log.first(),
                Some(LogEntry::Gam(_) | LogEntry::Cgam(_) | LogEntry::Rbl(_))
            )
        {
            let core = projected_core(tok);
            if let Some((slot, cargo, tail)) = arrival(&core) {
                arrivals
                    .entry(core.path.clone())
                    .or_default()
                    .push(Arrival {
                        slot,
                        cargo,
                        tail,
                        log: core.log,
                        frames: core.rs.into_inner(),
                        storage: core.ks.into_inner(),
                    });
            }
        }
    }
    let mut transparency_violations = 0;
    let mut vacuous_positions = 0;
    let mut vacuous_keys = 0;
    for (position, keys) in certificate {
        let projected_keys: Vec<KdKey> = keys.iter().map(project_key).collect();
        let Some(here) = arrivals.get(position) else {
            vacuous_positions += 1;
            continue;
        };
        if !transparent(here, &projected_keys) {
            transparency_violations += 1;
        }
        for key in &projected_keys {
            if !here.iter().any(|a| {
                a.frames
                    .iter()
                    .any(|f| f.gate == key.gate && f.instance == key.instance)
            }) {
                vacuous_keys += 1;
            }
        }
    }

    let wf_violations = if image_ok {
        let mut cache = WfCache::new();
        carrier
            .order
            .iter()
            .filter(|state| !shadow_wf_image_checked_cached(compiled, state, &mut cache).is_empty())
            .count()
    } else {
        carrier.order.len()
    };
    #[derive(Clone, Copy)]
    struct TargetIn {
        first_src: usize,
        second_src: usize,
        distinct_srcs: u8,
        all_fire_h: bool,
        has_custom: bool,
    }
    let mut incoming = vec![
        TargetIn {
            first_src: usize::MAX,
            second_src: usize::MAX,
            distinct_srcs: 0,
            all_fire_h: true,
            has_custom: false,
        };
        carrier.order.len()
    ];
    let mut adapter_errors = 0;
    for (source, rows) in &carrier.columns {
        for (_, rule, target) in rows {
            let slot = &mut incoming[*target];
            let s = *source;
            if slot.distinct_srcs == 0 {
                slot.first_src = s;
                slot.distinct_srcs = 1;
            } else if slot.distinct_srcs == 1 {
                if s != slot.first_src {
                    slot.second_src = s;
                    slot.distinct_srcs = 2;
                }
            } else if slot.distinct_srcs == 2 && s != slot.first_src && s != slot.second_src {
                slot.distinct_srcs = 3;
            }
            if rule.as_ref() != "fire-h" {
                slot.all_fire_h = false;
            }
            if super::shadow::is_custom_rule(rule) {
                slot.has_custom = true;
            }
            if matches!(
                rule.as_ref(),
                "error-pop-err"
                    | "error-stuck"
                    | "error-machine-exception"
                    | "error-invalid-kernel-target"
            ) {
                adapter_errors += 1;
            }
        }
    }
    let mut range_violations = 0;
    for slot in &incoming {
        if slot.distinct_srcs == 0 {
            continue;
        }
        if slot.distinct_srcs > 1 && !(slot.distinct_srcs == 2 && slot.all_fire_h) {
            range_violations += 1;
        }
        if slot.has_custom && slot.distinct_srcs != 1 {
            range_violations += 1;
        }
    }
    let error_terminals = carrier
        .order
        .iter()
        .filter(|s| {
            matches!(
                s,
                NfState::RunDone(NfTerminal::Error { .. })
                    | NfState::Done {
                        terminal: NfTerminal::Error { .. },
                        ..
                    }
            )
        })
        .count();
    let output_violations = carrier
        .order
        .iter()
        .filter(|s| match s {
            NfState::RunDone(NfTerminal::Halt { output, .. })
            | NfState::Done {
                terminal: NfTerminal::Halt { output, .. },
                ..
            } => !closed_nf(output, 0),
            _ => false,
        })
        .count();
    let certified = wf_violations == 0
        && transparency_violations == 0
        && vacuous_positions == 0
        && vacuous_keys == 0
        && range_violations == 0
        && adapter_errors == 0
        && error_terminals == 0
        && output_violations == 0
        && gram.nonunit == 0
        && gram.nonorthogonal == 0;
    Ok(AuditReport {
        certified,
        basis: gram.basis,
        certificate_positions: certificate.len(),
        wf_violations,
        transparency_violations,
        vacuous_positions,
        vacuous_keys,
        range_violations,
        adapter_errors,
        error_terminals,
        output_violations,
        nonunit: gram.nonunit,
        nonorthogonal: gram.nonorthogonal,
    })
}

/// Exact ideal H/T/CNOT column in the same little-endian wire convention as
/// the compiler battery (`wire 0` is the low bit).
pub fn ideal_column(circuit: &Circuit, basis: usize) -> Option<Vec<super::amp::Amp>> {
    if basis >= (1usize.checked_shl(circuit.width as u32)?) {
        return None;
    }
    let mut state = vec![super::amp::Amp::ZERO; 1usize.checked_shl(circuit.width as u32)?];
    state[basis] = super::amp::Amp::ONE;
    for gate in &circuit.gates {
        let mut out = vec![super::amp::Amp::ZERO; state.len()];
        match gate.kind {
            super::compiler::Kind::H => {
                for (source, amplitude) in state.iter().copied().enumerate() {
                    let bit = (source >> gate.first) & 1;
                    let target = source ^ (1 << gate.first);
                    let diagonal = if bit == 1 {
                        amplitude.div_sqrt2()?.neg()?
                    } else {
                        amplitude.div_sqrt2()?
                    };
                    out[source] = out[source].add(diagonal)?;
                    out[target] = out[target].add(amplitude.div_sqrt2()?)?;
                }
            }
            super::compiler::Kind::T => {
                for (source, amplitude) in state.iter().copied().enumerate() {
                    let value = if ((source >> gate.first) & 1) == 1 {
                        amplitude.mul_omega()?
                    } else {
                        amplitude
                    };
                    out[source] = out[source].add(value)?;
                }
            }
            super::compiler::Kind::Cx => {
                let target = gate.second?;
                for (source, amplitude) in state.iter().copied().enumerate() {
                    let image = source ^ (((source >> gate.first) & 1) << target);
                    out[image] = out[image].add(amplitude)?;
                }
            }
        }
        state = out;
    }
    Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qalc::compiler::{Circuit, Op};

    #[test]
    fn structural_admission_bypasses_carriers_and_rejects_mutation() {
        let c = Circuit::new(2, vec![Op::h(0), Op::cx(0, 1)]).unwrap();
        let compiled = super::super::compiler::compile_circuit(&c).unwrap();
        let admitted = structural_admission(&compiled.term).unwrap().unwrap();
        assert_eq!(admitted.circuit(), &c);
        assert_eq!(
            admitted.certificate(),
            &compiler_certificate(&compiled).unwrap()
        );
        let Term::App(f, _) = &compiled.term else {
            unreachable!()
        };
        let mutated = Term::App(f.clone(), Box::new(Term::Gate(GateName::H)));
        assert!(structural_admission(&mutated).unwrap().is_none());
    }
}
