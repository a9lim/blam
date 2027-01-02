//! A call-by-need strong normalizer for *running* programs — the engine
//! behind `blam blc run` and `blam uni`.
//!
//! The KN machine ([`super::machine`]) is call-by-name and keeps every
//! environment cell until its run ends: exactly right for counting
//! leftmost-outermost β-steps over a census, and wrong for running a
//! program that leans on sharing, such as Tromp's brainfuck interpreter,
//! which call-by-name re-evaluates from the start at every step. This is a
//! lazy Krivine machine in the style of Sestoft's: arguments become
//! thunks, a thunk is evaluated at most once and updated with its weak
//! head normal form, and environments are reference-counted inside an
//! instance-owned slab, so memory is the live data, not the history, with
//! zero per-step heap allocations and zero thread-local accounting. Strong
//! normalization is readback: a closure is entered under a fresh rigid
//! variable, a neutral term's arguments are read back in order, and the
//! normal form's bits stream into a [`Sink`] as they are decided — the
//! same sinks the KN machine feeds, so an endless output list streams.
//!
//! Normal forms are unique, so where both engines finish they emit the
//! same bits (`tests/differential.rs` checks every closed term through 20
//! bits). β-counts differ by design: this machine contracts each shared
//! redex once. One verdict is new: a thunk demanded while it is already
//! under evaluation (a black hole) means its weak head normal form needs
//! itself, so the term has no normal form — [`Stop::Loop`], the `<<loop>>`
//! of a Haskell run.
//!
//! Everything is iterative: evaluation, readback, and teardown (a long
//! input list is a long chain of cells, and dropping it recursively would
//! overflow the stack).

use super::machine::{Node, Pool, Sink};

/// Budgets for one run. Every field is a hard cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// β-contractions.
    pub beta: u64,
    /// Machine steps (one per term node entered, and one per readback
    /// job).
    pub work: u64,
    /// Live heap objects (thunks, environment cells, spine cells) plus
    /// machine stack and readback entries, each a few dozen bytes: the
    /// memory cap. Every allocation and every push is counted where it
    /// happens, and the run stops at the first check after the count
    /// crosses the cap, which is at most a few objects later (one machine
    /// step allocates a bounded number; the loops that allocate more check
    /// as they go).
    pub live: u64,
}

impl Default for Limits {
    /// No β or step cap; 2²⁶ live objects (a few GB).
    fn default() -> Self {
        Limits {
            beta: u64::MAX,
            work: u64::MAX,
            live: 1 << 26,
        }
    }
}

/// Why a run stopped without a complete normal form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// [`Limits::beta`] reached.
    Beta,
    /// [`Limits::work`] reached.
    Work,
    /// [`Limits::live`] reached.
    Memory,
    /// A black hole: the term has no normal form.
    Loop,
    /// The sink asked to stop ([`Sink::CAN_ABORT`]).
    Aborted,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Stop::Beta => "beta budget exhausted",
            Stop::Work => "step budget exhausted",
            Stop::Memory => "live-memory cap reached",
            Stop::Loop => "a value depends on itself, so there is no normal form",
            Stop::Aborted => "the sink asked to stop",
        })
    }
}

impl std::error::Error for Stop {}

/// What a finished run cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// β-contractions performed (shared redexes once).
    pub beta: u64,
    /// Machine steps.
    pub work: u64,
    /// The most heap objects plus stack and readback entries alive at once.
    pub peak_live: u64,
}

/// Sentinel index for empty `Env` / `Spine` (slab indices never reach `u32::MAX`).
const NONE: u32 = u32::MAX;

type ThunkId = u32;
type Env = u32;
type Spine = u32;

/// One environment cell: the innermost binding and the rest.
#[derive(Clone, Copy)]
struct CellSlot {
    rc: u32,
    val: ThunkId,
    next: Env,
}

/// A neutral term's arguments, newest last (a snoc list).
#[derive(Clone, Copy)]
struct SpineSlot {
    rc: u32,
    arg: ThunkId,
    prev: Spine,
    len: u32,
}

#[derive(Clone, Copy)]
struct ThunkSlot {
    rc: u32,
    state: State,
}

const _: () = assert!(std::mem::size_of::<ThunkSlot>() == 16);

#[derive(Clone, Copy)]
enum State {
    /// A term and its environment, not yet evaluated.
    Delayed(u32, Env),
    /// Evaluated closure WHNF: a `Lam` node and its environment.
    Clo(u32, Env),
    /// Evaluated neutral WHNF: rigid binder level (1-based from outside) + spine.
    Neu(u32, Spine),
    /// Under evaluation: a black hole.
    Busy,
    /// The rest of the input list, not yet read ([`Lazy::normalize_input`]).
    Input,
}

impl State {
    #[inline(always)]
    fn from_value(v: Value) -> Self {
        match v {
            Value::Clo(lam, e) => State::Clo(lam, e),
            Value::Neu(lvl, s) => State::Neu(lvl, s),
        }
    }
}

#[derive(Clone, Copy)]
enum Value {
    /// A closure: a `Lam` node and its environment.
    Clo(u32, Env),
    /// A rigid variable (a binder level, 1-based from the outside)
    /// applied to arguments.
    Neu(u32, Spine),
}

#[derive(Clone, Copy)]
enum Frame {
    Arg(ThunkId),
    Upd(ThunkId),
}

/// A readback job: a value already in weak head normal form, or a thunk.
#[derive(Clone, Copy)]
enum Job {
    Val(Value),
    Force(ThunkId),
}

/// A zero-refcount slab handle whose child releases are deferred to the
/// iterative graveyard loop.
#[derive(Clone, Copy)]
enum Grave {
    C(u32),
    T(u32),
    S(u32),
}

/// Instance-owned slab arenas, free lists, and live-object accounting.
///
/// Keeping all runtime objects and counters on `Lazy` eliminates malloc/free
/// and thread-local lookups from the hot path, and makes nested `Lazy` runs
/// structurally independent.
#[derive(Default)]
struct Slab {
    thunks: Vec<ThunkSlot>,
    cells: Vec<CellSlot>,
    spines: Vec<SpineSlot>,
    free_thunks: Vec<u32>,
    free_cells: Vec<u32>,
    free_spines: Vec<u32>,
    grave: Vec<Grave>,
    live: u64,
    cap: u64,
    peak: u64,
    over: bool,
}

impl Slab {
    #[inline]
    fn born(&mut self) {
        let n = self.live + 1;
        self.live = n;
        if n > self.peak {
            self.peak = n;
            if n > self.cap {
                self.over = true;
            }
        }
    }

    #[inline]
    fn died(&mut self) {
        debug_assert!(self.live > 0);
        self.live -= 1;
    }

    #[inline]
    fn reset(&mut self, cap: u64) {
        self.thunks.clear();
        self.cells.clear();
        self.spines.clear();
        self.free_thunks.clear();
        self.free_cells.clear();
        self.free_spines.clear();
        self.grave.clear();
        self.live = 0;
        self.cap = cap;
        self.peak = 0;
        self.over = false;
    }

    fn trim_oversized(&mut self) {
        const KEEP: usize = 1 << 18;
        if self.thunks.capacity() > KEEP {
            self.thunks = Vec::new();
        }
        if self.cells.capacity() > KEEP {
            self.cells = Vec::new();
        }
        if self.spines.capacity() > KEEP {
            self.spines = Vec::new();
        }
        if self.free_thunks.capacity() > KEEP {
            self.free_thunks = Vec::new();
        }
        if self.free_cells.capacity() > KEEP {
            self.free_cells = Vec::new();
        }
        if self.free_spines.capacity() > KEEP {
            self.free_spines = Vec::new();
        }
        if self.grave.capacity() > KEEP {
            self.grave = Vec::new();
        }
    }

    #[inline]
    fn alloc_thunk(&mut self, state: State) -> ThunkId {
        self.born();
        if let Some(id) = self.free_thunks.pop() {
            self.thunks[id as usize] = ThunkSlot { rc: 1, state };
            id
        } else {
            let id = self.thunks.len() as u32;
            debug_assert_ne!(id, NONE);
            self.thunks.push(ThunkSlot { rc: 1, state });
            id
        }
    }

    #[inline]
    fn cons(&mut self, val: ThunkId, next: Env) -> Env {
        self.born();
        if let Some(id) = self.free_cells.pop() {
            self.cells[id as usize] = CellSlot { rc: 1, val, next };
            id
        } else {
            let id = self.cells.len() as u32;
            debug_assert_ne!(id, NONE);
            self.cells.push(CellSlot { rc: 1, val, next });
            id
        }
    }

    #[inline]
    fn snoc(&mut self, prev: Spine, arg: ThunkId) -> Spine {
        self.born();
        let len = if prev == NONE {
            1
        } else {
            self.spines[prev as usize].len + 1
        };
        if let Some(id) = self.free_spines.pop() {
            self.spines[id as usize] = SpineSlot {
                rc: 1,
                arg,
                prev,
                len,
            };
            id
        } else {
            let id = self.spines.len() as u32;
            debug_assert_ne!(id, NONE);
            self.spines.push(SpineSlot {
                rc: 1,
                arg,
                prev,
                len,
            });
            id
        }
    }

    #[inline]
    fn retain_thunk(&mut self, id: ThunkId) -> ThunkId {
        self.thunks[id as usize].rc += 1;
        id
    }

    #[inline]
    fn retain_env(&mut self, e: Env) -> Env {
        if e != NONE {
            self.cells[e as usize].rc += 1;
        }
        e
    }

    #[inline]
    fn retain_spine(&mut self, s: Spine) -> Spine {
        if s != NONE {
            self.spines[s as usize].rc += 1;
        }
        s
    }

    #[inline]
    fn retain_value(&mut self, v: Value) -> Value {
        match v {
            Value::Clo(_, e) => {
                self.retain_env(e);
            }
            Value::Neu(_, s) => {
                self.retain_spine(s);
            }
        }
        v
    }

    /// Release one reference to a thunk, handling the single-node free inline
    /// and only entering `drain_grave` when a child also hits rc == 0.
    #[inline]
    fn release_thunk(&mut self, id: ThunkId) {
        let slot = &mut self.thunks[id as usize];
        debug_assert!(slot.rc > 0);
        slot.rc -= 1;
        if slot.rc == 0 {
            let state = std::mem::replace(&mut slot.state, State::Busy);
            self.died();
            self.free_thunks.push(id);
            match state {
                State::Delayed(_, e) | State::Clo(_, e) => {
                    self.dec_env_queued(e);
                }
                State::Neu(_, s) => {
                    self.dec_spine_queued(s);
                }
                State::Busy | State::Input => {}
            }
            if !self.grave.is_empty() {
                self.drain_grave();
            }
        }
    }

    #[inline]
    fn release_env(&mut self, mut e: Env) {
        while e != NONE {
            let slot = &mut self.cells[e as usize];
            debug_assert!(slot.rc > 0);
            slot.rc -= 1;
            if slot.rc != 0 {
                break;
            }
            let cell = *slot;
            self.died();
            self.free_cells.push(e);
            self.dec_thunk_queued(cell.val);
            e = cell.next;
        }
        if !self.grave.is_empty() {
            self.drain_grave();
        }
    }

    #[inline]
    fn release_spine(&mut self, mut s: Spine) {
        while s != NONE {
            let slot = &mut self.spines[s as usize];
            debug_assert!(slot.rc > 0);
            slot.rc -= 1;
            if slot.rc != 0 {
                break;
            }
            let sp = *slot;
            self.died();
            self.free_spines.push(s);
            self.dec_thunk_queued(sp.arg);
            s = sp.prev;
        }
        if !self.grave.is_empty() {
            self.drain_grave();
        }
    }

    #[inline]
    fn release_value(&mut self, v: Value) {
        match v {
            Value::Clo(_, e) => self.release_env(e),
            Value::Neu(_, s) => self.release_spine(s),
        }
    }

    #[inline]
    fn dec_thunk_queued(&mut self, id: ThunkId) {
        let slot = &mut self.thunks[id as usize];
        debug_assert!(slot.rc > 0);
        slot.rc -= 1;
        if slot.rc == 0 {
            self.grave.push(Grave::T(id));
        }
    }

    #[inline]
    fn dec_env_queued(&mut self, e: Env) {
        if e == NONE {
            return;
        }
        let slot = &mut self.cells[e as usize];
        debug_assert!(slot.rc > 0);
        slot.rc -= 1;
        if slot.rc == 0 {
            self.grave.push(Grave::C(e));
        }
    }

    #[inline]
    fn dec_spine_queued(&mut self, s: Spine) {
        if s == NONE {
            return;
        }
        let slot = &mut self.spines[s as usize];
        debug_assert!(slot.rc > 0);
        slot.rc -= 1;
        if slot.rc == 0 {
            self.grave.push(Grave::S(s));
        }
    }

    fn drain_grave(&mut self) {
        while let Some(g) = self.grave.pop() {
            match g {
                Grave::C(id) => {
                    let cell = self.cells[id as usize];
                    self.died();
                    self.free_cells.push(id);
                    self.dec_thunk_queued(cell.val);
                    self.dec_env_queued(cell.next);
                }
                Grave::S(id) => {
                    let sp = self.spines[id as usize];
                    self.died();
                    self.free_spines.push(id);
                    self.dec_thunk_queued(sp.arg);
                    self.dec_spine_queued(sp.prev);
                }
                Grave::T(id) => {
                    let state = std::mem::replace(&mut self.thunks[id as usize].state, State::Busy);
                    self.died();
                    self.free_thunks.push(id);
                    match state {
                        State::Delayed(_, e) | State::Clo(_, e) => self.dec_env_queued(e),
                        State::Neu(_, s) => self.dec_spine_queued(s),
                        State::Busy | State::Input => {}
                    }
                }
            }
        }
    }

    /// Overwrite thunk `id` with evaluated `v`, releasing its previous state.
    #[inline]
    fn set_thunk(&mut self, id: ThunkId, v: Value) {
        let old = std::mem::replace(&mut self.thunks[id as usize].state, State::from_value(v));
        match old {
            State::Delayed(_, e) | State::Clo(_, e) => self.release_env(e),
            State::Neu(_, s) => self.release_spine(s),
            State::Busy | State::Input => {}
        }
    }

    /// De Bruijn variable `n` (1-based) of `env`, returning a newly retained
    /// handle to its thunk.
    #[inline]
    fn lookup(&mut self, env: Env, n: u32) -> ThunkId {
        let mut c = env;
        debug_assert_ne!(c, NONE, "closed terms bind every variable");
        for _ in 1..n {
            c = self.cells[c as usize].next;
            debug_assert_ne!(c, NONE, "closed terms bind every variable");
        }
        let th = self.cells[c as usize].val;
        self.retain_thunk(th)
    }
}

/// For every node of the pool: is it a closed normal form (a term with no
/// free variable and no redex, which is its own normal form)? Children
/// precede parents in a pool, so one forward pass settles it. Also says
/// whether `root` is closed. (The whole pool, not just `root`'s prefix:
/// input can bring in nodes pushed after the root.)
fn scan(pool: &Pool, root: u32, free: &mut Vec<u32>, cnf: &mut Vec<bool>) -> bool {
    let n = pool.len();
    free.clear();
    free.resize(n, 0);
    cnf.clear();
    cnf.resize(n, false);
    for i in 0..n {
        let (f, ok) = match pool.node(i as u32) {
            Node::Var(k) => (k, true),
            Node::Lam(b) => (free[b as usize].saturating_sub(1), cnf[b as usize]),
            Node::App(x, a) => (
                free[x as usize].max(free[a as usize]),
                cnf[x as usize] && cnf[a as usize] && !matches!(pool.node(x), Node::Lam(_)),
            ),
        };
        free[i] = f;
        cnf[i] = ok;
    }
    let closed = free[root as usize] == 0;
    for i in 0..n {
        cnf[i] = cnf[i] && free[i] == 0;
    }
    closed
}

/// An input element, or what an input list ends in: a closed term of the
/// pool (a bit, a byte, nil — each a lambda), or the variable of marker
/// binder `level` (1-based, outermost first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Term(u32),
    Marker(u32),
}

/// One step of an input list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Cell(Item),
    End(Item),
}

/// An input list read lazily, as the program demands it
/// ([`Lazy::normalize_input`]).
pub trait Input {
    /// The next step, asked for in order, once per cell, and never again
    /// after an `End`. Call `idle` before blocking (on a terminal or a
    /// pipe): a sink holding output delivers it, and if `idle` returns
    /// `false` the run is over — return `None` without reading.
    fn next(&mut self, idle: &mut dyn FnMut() -> bool) -> Option<Next>;
}

/// The input of a run without one.
struct NoInput;

impl Input for NoInput {
    fn next(&mut self, _: &mut dyn FnMut() -> bool) -> Option<Next> {
        unreachable!("a run without input never reads it")
    }
}

/// The machine. Reusable; each [`Lazy::normalize`] starts afresh.
#[derive(Default)]
pub struct Lazy {
    slab: Slab,
    stack: Vec<Frame>,
    jobs: Vec<(Job, u32)>,
    /// Reusable scratch for neutral spine argument reversal during readback.
    args_buf: Vec<ThunkId>,
    // Per pool node: a closed normal form, read back by emitting it; its
    // scan scratch; and the stack that emission walks it with.
    scan_free: Vec<u32>,
    cnf: Vec<bool>,
    emit: Vec<u32>,
    // Input runs: the cell template `λz. z 2 3`, how many marker binders
    // the output opens with, and the rigid variables readback gave them.
    cell: u32,
    markers: u32,
    marker_rigids: Vec<ThunkId>,
    limits: Limits,
    stats: Stats,
}

impl std::fmt::Debug for Lazy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lazy")
            .field("limits", &self.limits)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Lazy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalize the closed term at `root`, streaming the normal form's
    /// bits into `sink`.
    ///
    /// # Panics
    /// If the term is open: every variable must be bound.
    pub fn normalize<S: Sink>(
        &mut self,
        pool: &Pool,
        root: u32,
        limits: Limits,
        sink: &mut S,
    ) -> Result<Stats, Stop> {
        self.markers = 0;
        self.start(pool, root, false, &mut NoInput, limits, sink)
    }

    /// Normalize `body` with its input list read lazily from `input`, where
    /// the closed term at `root` is `λI. body`: the run computes the normal
    /// form of `body[I := the input list]`. The list is built cell by cell
    /// as the program first demands each one, so a program that never
    /// reads its input never waits for it, and input need not fit in
    /// memory. `cell` is a pool node for the cell template `λz. z 2 3`
    /// (its free variables are a cell's head and tail). `body` must open
    /// with `markers` lambdas, the marker binders of
    /// [`super::io::Reader`]; input items may name them. Input nodes may
    /// sit anywhere in the pool.
    ///
    /// # Panics
    /// If `root` is not a closed lambda whose body opens with `markers`
    /// lambdas.
    #[allow(clippy::too_many_arguments)]
    pub fn normalize_input<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        root: u32,
        cell: u32,
        markers: u32,
        input: &mut I,
        limits: Limits,
        sink: &mut S,
    ) -> Result<Stats, Stop> {
        let Node::Lam(body) = pool.node(root) else {
            panic!("an input run's root binds the input: λI. body")
        };
        // Marker items name the binders readback meets first, so they must
        // open the body itself, before any input can be demanded.
        let mut t = body;
        for _ in 0..markers {
            match pool.node(t) {
                Node::Lam(b) => t = b,
                _ => panic!("an input run's body opens with its {markers} marker binders"),
            }
        }
        self.cell = cell;
        self.markers = markers;
        self.start(pool, body, true, input, limits, sink)
    }

    fn start<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        root: u32,
        with_input: bool,
        input: &mut I,
        limits: Limits,
        sink: &mut S,
    ) -> Result<Stats, Stop> {
        let closed = scan(pool, root, &mut self.scan_free, &mut self.cnf);
        assert!(closed || with_input, "the lazy machine runs closed terms");
        self.slab.reset(limits.live);
        self.stack.clear();
        self.jobs.clear();
        self.marker_rigids.clear();
        self.limits = limits;
        self.stats = Stats::default();
        // The input binding is the run's first allocation, inside its
        // budget.
        let env = if with_input {
            let th = self.slab.alloc_thunk(State::Input);
            self.slab.cons(th, NONE)
        } else {
            NONE
        };
        let r = self.run(pool, root, env, input, sink);
        // Release marker rigids, frames, and jobs iteratively (keeps `peak`
        // accurate and verifies zero refcount leaks in debug builds).
        while let Some(th) = self.marker_rigids.pop() {
            self.slab.release_thunk(th);
        }
        while let Some(f) = self.pop_frame() {
            match f {
                Frame::Arg(t) | Frame::Upd(t) => self.slab.release_thunk(t),
            }
        }
        while let Some((job, _)) = self.pop_job() {
            match job {
                Job::Val(v) => self.slab.release_value(v),
                Job::Force(t) => self.slab.release_thunk(t),
            }
        }
        debug_assert_eq!(self.slab.live, 0, "lazy slab refcount leak");
        self.stats.peak_live = self.slab.peak;
        self.slab.trim_oversized();
        r.map(|()| self.stats)
    }

    // Frames and jobs are memory too: they are counted like heap objects,
    // so the cap and the peak cover them where they are pushed.
    #[inline]
    fn push_frame(&mut self, f: Frame) {
        self.slab.born();
        self.stack.push(f);
    }

    #[inline]
    fn pop_frame(&mut self) -> Option<Frame> {
        let f = self.stack.pop();
        if f.is_some() {
            self.slab.died();
        }
        f
    }

    #[inline]
    fn push_job(&mut self, j: (Job, u32)) {
        self.slab.born();
        self.jobs.push(j);
    }

    #[inline]
    fn pop_job(&mut self) -> Option<(Job, u32)> {
        let j = self.jobs.pop();
        if j.is_some() {
            self.slab.died();
        }
        j
    }

    fn run<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        root: u32,
        env: Env,
        inp: &mut I,
        sink: &mut S,
    ) -> Result<(), Stop> {
        let v = self.whnf(pool, root, env, inp, sink)?;
        self.push_job((Job::Val(v), 0));
        self.readback(pool, inp, sink)?;
        // A run that crossed the cap after its last check is still over.
        if self.slab.over {
            return Err(Stop::Memory);
        }
        Ok(())
    }

    /// Strong readback: pop a job, bring it to weak head normal form, emit
    /// its head, and queue what lies under it.
    fn readback<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        inp: &mut I,
        sink: &mut S,
    ) -> Result<(), Stop> {
        while let Some((job, depth)) = self.pop_job() {
            // Each job is a step: forcing an evaluated thunk costs no other,
            // and a normal form shared k levels deep reads back 2^k neutral
            // nodes from k β-steps, so without this charge the budgets and
            // the abort poll never hear it.
            if let Err(e) = self.tick(sink) {
                match job {
                    Job::Val(v) => self.slab.release_value(v),
                    Job::Force(t) => self.slab.release_thunk(t),
                }
                return Err(e);
            }
            let v = match job {
                Job::Val(v) => v,
                Job::Force(t) => self.force_owned(pool, t, inp, sink)?,
            };
            match v {
                // A closed normal form is its own normal form: no
                // evaluation, no allocation (input passing through a
                // program is the common case).
                Value::Clo(lam, env) if self.cnf[lam as usize] => {
                    self.slab.release_env(env);
                    self.emit_closed(pool, lam, sink)?;
                }
                Value::Clo(lam, env) => {
                    sink.lam();
                    let Node::Lam(body) = pool.node(lam) else {
                        unreachable!("closures hold lambdas")
                    };
                    let rigid = self.slab.alloc_thunk(State::Neu(depth + 1, NONE));
                    if depth < self.markers {
                        // A marker binder: input items may name it.
                        let m = self.slab.retain_thunk(rigid);
                        self.marker_rigids.push(m);
                    }
                    let next_env = self.slab.cons(rigid, env);
                    let v = self.whnf(pool, body, next_env, inp, sink)?;
                    self.push_job((Job::Val(v), depth + 1));
                }
                Value::Neu(level, spine) => {
                    if spine == NONE {
                        sink.var(depth - level + 1);
                        continue;
                    }
                    let n = self.slab.spines[spine as usize].len;
                    let mut args = std::mem::take(&mut self.args_buf);
                    args.clear();
                    let mut s = spine;
                    while s != NONE {
                        let node = self.slab.spines[s as usize];
                        let a = self.slab.retain_thunk(node.arg);
                        args.push(a);
                        s = node.prev;
                    }
                    sink.apps(n as usize);
                    sink.var(depth - level + 1);
                    // `args` is newest first, so the first argument ends
                    // up on top and is read back first.
                    let mut mem_err = false;
                    for a in args.drain(..) {
                        if mem_err {
                            self.slab.release_thunk(a);
                            continue;
                        }
                        self.push_job((Job::Force(a), depth));
                        if self.slab.over {
                            mem_err = true;
                        }
                    }
                    self.slab.release_spine(spine);
                    self.args_buf = args;
                    if mem_err {
                        return Err(Stop::Memory);
                    }
                }
            }
        }
        Ok(())
    }

    /// Emit the closed normal form at pool node `id` as it stands: one
    /// step of work per node, abort polls as for any step, and its
    /// traversal stack held to the memory cap. Nothing else allocates
    /// meanwhile, so the live count is read once.
    fn emit_closed<S: Sink>(&mut self, pool: &Pool, id: u32, sink: &mut S) -> Result<(), Stop> {
        let live0 = self.slab.live;
        let cap = self.slab.cap;
        let mut stack = std::mem::take(&mut self.emit);
        stack.clear();
        stack.push(id);
        let mut most = 1u64;
        let r = loop {
            let Some(id) = stack.pop() else { break Ok(()) };
            self.stats.work += 1;
            if self.stats.work > self.limits.work {
                break Err(Stop::Work);
            }
            if S::CAN_ABORT && self.stats.work & 0xFF == 0 && sink.aborted() {
                break Err(Stop::Aborted);
            }
            match pool.node(id) {
                Node::Var(n) => sink.var(n),
                Node::Lam(b) => {
                    sink.lam();
                    stack.push(b);
                }
                Node::App(f, a) => {
                    sink.app();
                    stack.push(a);
                    stack.push(f);
                }
            }
            if stack.len() as u64 > most {
                most = stack.len() as u64;
                if live0 + most > cap {
                    break Err(Stop::Memory);
                }
            }
        };
        if live0 + most > self.slab.peak {
            self.slab.peak = live0 + most;
        }
        self.emit = stack;
        r
    }

    #[inline]
    fn tick<S: Sink>(&mut self, sink: &S) -> Result<(), Stop> {
        self.stats.work += 1;
        if self.stats.work > self.limits.work {
            return Err(Stop::Work);
        }
        if self.slab.over {
            return Err(Stop::Memory);
        }
        // Polled every 256 steps: a sink that wants to stop is heard
        // within that many, at a fraction of the cost of asking each time.
        if S::CAN_ABORT && self.stats.work & 0xFF == 0 && sink.aborted() {
            return Err(Stop::Aborted);
        }
        Ok(())
    }

    /// Force an owned thunk `t` and consume the caller's reference to `t`.
    /// When `t` is uniquely owned (`rc == 1`), frees `t` directly without
    /// writing back and retaining/releasing the value.
    fn force_owned<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        t: ThunkId,
        inp: &mut I,
        sink: &S,
    ) -> Result<Value, Stop> {
        let slot = &self.slab.thunks[t as usize];
        let state = slot.state;
        let rc = slot.rc;
        match state {
            State::Clo(lam, e) => {
                if rc == 1 {
                    let s = &mut self.slab.thunks[t as usize];
                    s.rc = 0;
                    s.state = State::Busy;
                    self.slab.died();
                    self.slab.free_thunks.push(t);
                    Ok(Value::Clo(lam, e))
                } else {
                    let e2 = self.slab.retain_env(e);
                    self.slab.release_thunk(t);
                    Ok(Value::Clo(lam, e2))
                }
            }
            State::Neu(lvl, sp) => {
                if rc == 1 {
                    let s = &mut self.slab.thunks[t as usize];
                    s.rc = 0;
                    s.state = State::Busy;
                    self.slab.died();
                    self.slab.free_thunks.push(t);
                    Ok(Value::Neu(lvl, sp))
                } else {
                    let sp2 = self.slab.retain_spine(sp);
                    self.slab.release_thunk(t);
                    Ok(Value::Neu(lvl, sp2))
                }
            }
            State::Delayed(term, env) => {
                self.slab.thunks[t as usize].state = State::Busy;
                // `whnf` takes ownership of `env`.
                let v = match self.whnf(pool, term, env, inp, sink) {
                    Ok(v) => v,
                    Err(e) => {
                        self.slab.release_thunk(t);
                        return Err(e);
                    }
                };
                if self.slab.thunks[t as usize].rc == 1 {
                    self.slab.thunks[t as usize].rc = 0;
                    self.slab.died();
                    self.slab.free_thunks.push(t);
                } else {
                    let cloned = self.slab.retain_value(v);
                    self.slab.set_thunk(t, cloned);
                    self.slab.release_thunk(t);
                }
                Ok(v)
            }
            State::Input => {
                self.slab.thunks[t as usize].state = State::Busy;
                let v = match self.pull(inp, sink) {
                    Ok(v) => v,
                    Err(e) => {
                        self.slab.thunks[t as usize].state = State::Input;
                        self.slab.release_thunk(t);
                        return Err(e);
                    }
                };
                if self.slab.thunks[t as usize].rc == 1 {
                    self.slab.thunks[t as usize].rc = 0;
                    self.slab.died();
                    self.slab.free_thunks.push(t);
                } else {
                    let cloned = self.slab.retain_value(v);
                    self.slab.set_thunk(t, cloned);
                    self.slab.release_thunk(t);
                }
                Ok(v)
            }
            State::Busy => {
                self.slab.release_thunk(t);
                Err(Stop::Loop)
            }
        }
    }

    /// Read the input list's next cell: `λz. z head rest`, with `rest` the
    /// unread remainder, or the list's end. A run the sink has given up on
    /// stops here rather than block on a read.
    fn pull<S: Sink, I: Input>(&mut self, inp: &mut I, sink: &S) -> Result<Value, Stop> {
        if S::CAN_ABORT && sink.aborted() {
            return Err(Stop::Aborted);
        }
        let mut idle = || {
            sink.idle();
            !(S::CAN_ABORT && sink.aborted())
        };
        let next = inp.next(&mut idle).ok_or(Stop::Aborted)?;
        Ok(match next {
            Next::End(Item::Term(id)) => Value::Clo(id, NONE),
            Next::End(Item::Marker(level)) => Value::Neu(level, NONE),
            Next::Cell(it) => {
                let head = match it {
                    Item::Term(id) => self.slab.alloc_thunk(State::Clo(id, NONE)),
                    Item::Marker(level) => {
                        let th = self.marker_rigids[level as usize - 1];
                        self.slab.retain_thunk(th)
                    }
                };
                let rest = self.slab.alloc_thunk(State::Input);
                let tail_env = self.slab.cons(rest, NONE);
                let cell_env = self.slab.cons(head, tail_env);
                Value::Clo(self.cell, cell_env)
            }
        })
    }

    /// The thunk an argument becomes: a variable's own thunk (no
    /// indirection), an evaluated closure for a lambda, else delayed.
    /// Closed arguments (`scan_free[a] == 0`) drop `env` immediately so dead
    /// environment chains aren't retained.
    #[inline]
    fn arg(&mut self, pool: &Pool, a: u32, env: Env) -> ThunkId {
        match pool.node(a) {
            Node::Var(n) => self.slab.lookup(env, n),
            Node::Lam(_) => {
                let e = if self.scan_free[a as usize] == 0 {
                    NONE
                } else {
                    self.slab.retain_env(env)
                };
                self.slab.alloc_thunk(State::Clo(a, e))
            }
            Node::App(..) => {
                let e = if self.scan_free[a as usize] == 0 {
                    NONE
                } else {
                    self.slab.retain_env(env)
                };
                self.slab.alloc_thunk(State::Delayed(a, e))
            }
        }
    }

    /// Weak head normal form of `t` in `env` (takes ownership of `env`).
    /// Frames pushed here are consumed here: on success the stack is back
    /// where it stood.
    fn whnf<S: Sink, I: Input>(
        &mut self,
        pool: &Pool,
        mut t: u32,
        mut env: Env,
        inp: &mut I,
        sink: &S,
    ) -> Result<Value, Stop> {
        let base = self.stack.len();
        loop {
            if let Err(e) = self.tick(sink) {
                self.slab.release_env(env);
                return Err(e);
            }
            match pool.node(t) {
                Node::App(f, a) => {
                    let th = self.arg(pool, a, env);
                    self.push_frame(Frame::Arg(th));
                    t = f;
                }
                Node::Lam(b) => {
                    if self.stack.len() == base {
                        return Ok(Value::Clo(t, env));
                    }
                    match self.pop_frame().expect("above base") {
                        Frame::Arg(th) => {
                            self.stats.beta += 1;
                            if self.stats.beta > self.limits.beta {
                                self.slab.release_thunk(th);
                                self.slab.release_env(env);
                                return Err(Stop::Beta);
                            }
                            env = self.slab.cons(th, env);
                            t = b;
                        }
                        Frame::Upd(u) => {
                            let e = self.slab.retain_env(env);
                            self.slab.set_thunk(u, Value::Clo(t, e));
                            self.slab.release_thunk(u);
                        }
                    }
                }
                Node::Var(n) => {
                    // Generalized linear Var(n) walk: free `rc == 1` prefix cells
                    // on the fly and steal the n-th cell's thunk directly when
                    // unshared, avoiding double-traversing the environment chain.
                    let mut cur = env;
                    let mut rem = n - 1;
                    let th = loop {
                        let cell = self.slab.cells[cur as usize];
                        if rem == 0 {
                            if cell.rc == 1 {
                                self.slab.cells[cur as usize].rc = 0;
                                self.slab.died();
                                self.slab.free_cells.push(cur);
                                self.slab.release_env(cell.next);
                                break cell.val;
                            } else {
                                let v = self.slab.retain_thunk(cell.val);
                                self.slab.release_env(cur);
                                break v;
                            }
                        }
                        if cell.rc == 1 {
                            self.slab.cells[cur as usize].rc = 0;
                            self.slab.died();
                            self.slab.free_cells.push(cur);
                            self.slab.dec_thunk_queued(cell.val);
                            cur = cell.next;
                            rem -= 1;
                        } else {
                            let v = self.slab.lookup(cur, rem + 1);
                            self.slab.release_env(cur);
                            break v;
                        }
                    };
                    if !self.slab.grave.is_empty() {
                        self.slab.drain_grave();
                    }
                    let state = self.slab.thunks[th as usize].state;
                    match state {
                        State::Clo(lam, e) => {
                            if self.slab.thunks[th as usize].rc == 1 {
                                let s = &mut self.slab.thunks[th as usize];
                                s.rc = 0;
                                s.state = State::Busy;
                                self.slab.died();
                                self.slab.free_thunks.push(th);
                                env = e;
                            } else {
                                env = self.slab.retain_env(e);
                                self.slab.release_thunk(th);
                            }
                            t = lam;
                        }
                        State::Neu(level, mut spine) => {
                            if self.slab.thunks[th as usize].rc == 1 {
                                let s = &mut self.slab.thunks[th as usize];
                                s.rc = 0;
                                s.state = State::Busy;
                                self.slab.died();
                                self.slab.free_thunks.push(th);
                            } else {
                                spine = self.slab.retain_spine(spine);
                                self.slab.release_thunk(th);
                            }
                            while self.stack.len() > base {
                                match self.pop_frame().expect("above base") {
                                    Frame::Arg(a) => {
                                        spine = self.slab.snoc(spine, a);
                                        if self.slab.over {
                                            self.slab.release_spine(spine);
                                            return Err(Stop::Memory);
                                        }
                                    }
                                    Frame::Upd(u) => {
                                        let sp = self.slab.retain_spine(spine);
                                        self.slab.set_thunk(u, Value::Neu(level, sp));
                                        self.slab.release_thunk(u);
                                    }
                                }
                            }
                            return Ok(Value::Neu(level, spine));
                        }
                        State::Delayed(t2, e2) => {
                            self.slab.thunks[th as usize].state = State::Busy;
                            self.push_frame(Frame::Upd(th));
                            env = e2;
                            t = t2;
                        }
                        State::Input => {
                            self.slab.thunks[th as usize].state = State::Busy;
                            let v = match self.pull(inp, sink) {
                                Ok(v) => v,
                                Err(e) => {
                                    self.slab.thunks[th as usize].state = State::Input;
                                    self.slab.release_thunk(th);
                                    return Err(e);
                                }
                            };
                            if self.slab.thunks[th as usize].rc == 1 {
                                self.slab.thunks[th as usize].rc = 0;
                                self.slab.died();
                                self.slab.free_thunks.push(th);
                            } else {
                                let cloned = self.slab.retain_value(v);
                                self.slab.thunks[th as usize].state = State::from_value(cloned);
                                self.slab.release_thunk(th);
                            }
                            match v {
                                Value::Clo(lam, e) => {
                                    env = e;
                                    t = lam;
                                }
                                Value::Neu(level, mut spine) => {
                                    while self.stack.len() > base {
                                        match self.pop_frame().expect("above base") {
                                            Frame::Arg(a) => {
                                                spine = self.slab.snoc(spine, a);
                                                if self.slab.over {
                                                    self.slab.release_spine(spine);
                                                    return Err(Stop::Memory);
                                                }
                                            }
                                            Frame::Upd(u) => {
                                                let sp = self.slab.retain_spine(spine);
                                                self.slab.set_thunk(u, Value::Neu(level, sp));
                                                self.slab.release_thunk(u);
                                            }
                                        }
                                    }
                                    return Ok(Value::Neu(level, spine));
                                }
                            }
                        }
                        State::Busy => {
                            self.slab.release_thunk(th);
                            return Err(Stop::Loop);
                        }
                    }
                }
            }
        }
    }
}
