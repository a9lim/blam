//! Tromp's I/O conventions: how a BLC program receives its input and how
//! its normal form is read back as output (`AIT.lhs`, `uni.c`).
//!
//! A program runs applied to its input list, and its normal form is read
//! as a list. Lists are right-nested pairs `λz. z head tail` ending in
//! `nil = λx.λy.y`. A bit is a boolean in the wire's inverted polarity —
//! `0` is `true = λx.λy.x`, `1` is `false = λx.λy.y` (which is also nil) —
//! and a byte is a list of eight bits, most significant first.
//!
//! - [`list`], [`bits`] and [`bytes`] build input lists (`bitstoLC`,
//!   `bytestoLC`).
//! - [`bshow`] is `AIT.lhs`'s reading of a normal form, the one `blc run`
//!   prints: a list of bits or bytes shows as those bits or bytes, any other
//!   pair as `<x,y>`, and anything else as `(term)` in de Bruijn notation.
//! - [`Reader`] is a [`Sink`] that performs a reading *while* the machine
//!   streams the normal form, so an endless output list prints as it is
//!   produced. It speaks `blc run`'s reading ([`Dialect::Tromp`]) and
//!   `uni`'s bit and byte modes, which read the output by application,
//!   through [`uni_decoder`]: output that does not follow uni's protocol is
//!   an error.

use crate::blc::{app, lam, var, Term};
use crate::classical::machine::Sink;
use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// `true = λx.λy.x`, the bit `0`.
pub fn tru() -> Term {
    lam(lam(var(2)))
}

/// `false = λx.λy.y`: the bit `1`, and the empty list.
pub fn nil() -> Term {
    lam(lam(var(1)))
}

/// A list of `items` ending in `end` (Tromp's `foldr cons end`), where
/// `cons x y = λz. z x y`. Each item and `end` is read in the scope the
/// list itself sits in, and is shifted under the cell binders that end up
/// enclosing it, so open items keep pointing where they did.
pub fn list<I>(items: I, end: Term) -> Term
where
    I: IntoIterator<Item = Term>,
    I::IntoIter: DoubleEndedIterator + ExactSizeIterator,
{
    let items = items.into_iter();
    let mut k = items.len() as u32;
    let mut acc = shift(&end, k);
    for item in items.rev() {
        // Cell k (0-based) sits under k cells; its head under one more.
        k -= 1;
        let head = shift(&item, k + 1);
        acc = lam(app(app(var(1), head), acc));
    }
    acc
}

/// The bit `b` (`bittoLC`): `0` is `true`, `1` is `false`.
pub fn bit(b: bool) -> Term {
    if b {
        nil()
    } else {
        tru()
    }
}

/// The byte `c`: its eight bits, most significant first, ending in nil.
pub fn byte(c: u8) -> Term {
    list((0..8).rev().map(|j| bit(c >> j & 1 == 1)), nil())
}

/// `bitstoLC end`: one boolean per bit.
pub fn bits(bits: &[bool], end: Term) -> Term {
    list(bits.iter().map(|&b| bit(b)), end)
}

/// `bytestoLC end`: one eight-bit list per byte.
pub fn bytes(bytes: &[u8], end: Term) -> Term {
    list(bytes.iter().map(|&c| byte(c)), end)
}

/// uni's output decoder as a term, open in four marker binders: inside
/// `λE.λC.λT.λF`, `uni_decoder(bytes) out` normalizes to `out` rebuilt from
/// the markers alone — a list as `C head tail` or `E`, a bit as `T` (0) or
/// `F` (1), in byte mode each element a list of bits — exactly when `out`
/// follows uni's protocol: a list applied to a handler and an end value
/// calls the handler on a head, a tail and the end value, or returns the end
/// value; a bit applied to two values and a dummy returns one of them, or
/// the dummy (uni's dummy, and its end value, are its integer 0, which is
/// the bit 0). No program can produce a marker itself, so any other normal
/// form means the output broke the protocol. Read it with
/// [`Dialect::UniBits`] or [`Dialect::UniBytes`] and four markers.
pub fn uni_decoder(bytes: bool) -> Term {
    // Under `λE.λC.λT.λF` (depth 0: F=1, T=2, C=3, E=4), hoist `kt = λ_. T`
    // and `kf = λ_. F` once as reduced lambdas (avoiding an unreduced `K`
    // redex and two Delayed thunks per bit), and use direct self-application
    // `(λr. r r) (λs. λl. ... (s s t) ...)` instead of Curry `Y` (avoiding a
    // Delayed self-application thunk and Upd frame on every list cell).
    let kt = lam(var(3)); // λ_. T
    let kf = lam(var(2)); // λ_. F
    let self_app = lam(app(var(1), var(1)));

    // Bit-list decoder under `λkt.λkf.` (depth +2: kf=1, kt=2, F=3, T=4, C=5, E=6):
    //   (λr. r r) (λs. λl. l (λh.λt.λ_. C (h kt kf T) (s s t)) E)
    // Inside `λs.λl.λh.λt.λ_.`: _=1, t=2, h=3, l=4, s=5, kf=6, kt=7, F=8, T=9, C=10, E=11.
    let bit_cell = app(
        app(var(10), app(app(app(var(3), var(7)), var(6)), var(9))),
        app(app(var(5), var(5)), var(2)),
    );
    let bit_handler = lam(lam(lam(bit_cell)));
    // Inside `λs.λl.`: l=1, s=2, kf=3, kt=4, F=5, T=6, C=7, E=8.
    let bit_list = app(
        self_app.clone(),
        lam(lam(app(app(var(1), bit_handler), var(8)))),
    );

    let body = if bytes {
        // Unroll 8 bit-reading steps with hoisted handlers `h0..h8` (cached as
        // WHNF closures across all bytes by call-by-need), falling back to
        // recursive `bdec = bit_list` only for invalid >=9-bit lists. Cuts
        // per-byte work and β-steps ~24% and eliminates per-bit closure churn.
        //
        // Inside `λbdec.`: bdec=1, kf=2, kt=3, F=4, T=5, C=6, E=7.
        // `step = λnext. λh.λt.λ_. C (h kt kf T) (t next E)`
        // Inside `λbdec.λnext.λh.λt.λ_.`:
        //   _=1, t=2, h=3, next=4, bdec=5, kf=6, kt=7, F=8, T=9, C=10, E=11.
        let step_fn = lam(lam(lam(lam(app(
            app(var(10), app(app(app(var(3), var(7)), var(6)), var(9))),
            app(app(var(2), var(4)), var(11)),
        )))));
        // Inside `λbdec.λstep.`: step=1, bdec=2, kf=3, kt=4, F=5, T=6, C=7, E=8.
        // `h8 = λh.λt.λ_. C (h kt kf T) (bdec t)`
        // Inside `λbdec.λstep.λh.λt.λ_.`:
        //   _=1, t=2, h=3, step=4, bdec=5, kf=6, kt=7, F=8, T=9, C=10, E=11.
        let h8 = lam(lam(lam(app(
            app(var(10), app(app(app(var(3), var(7)), var(6)), var(9))),
            app(var(5), var(2)),
        ))));
        let mut h0 = h8;
        for _ in 0..8 {
            h0 = app(var(1), h0);
        }
        // Inside `λbdec.λstep.λh0.`: h0=1, step=2, bdec=3, kf=4, kt=5, F=6, T=7, C=8, E=9.
        // Inside `λbdec.λstep.λh0.λs.λl.λh.λt.λ_.`:
        //   _=1, t=2, h=3, l=4, s=5, h0=6, step=7, bdec=8, kf=9, kt=10, F=11, T=12, C=13, E=14.
        let byte_cell = app(
            app(var(13), app(app(var(3), var(6)), var(14))),
            app(app(var(5), var(5)), var(2)),
        );
        let byte_handler = lam(lam(lam(byte_cell)));
        // Inside `λbdec.λstep.λh0.λs.λl.`: l=1, s=2, h0=3, ..., E=11.
        let outer = app(self_app, lam(lam(app(app(var(1), byte_handler), var(11)))));
        app(lam(app(lam(app(lam(outer), h0)), step_fn)), bit_list)
    } else {
        bit_list
    };
    app(app(lam(lam(body)), kt), kf)
}

/// Free variables of `t` move out by `by` (closed terms come back as is).
fn shift(t: &Term, by: u32) -> Term {
    if by == 0 || t.is_closed() {
        return t.clone();
    }
    fn go(t: &Term, by: u32, depth: u32) -> Term {
        match t {
            Term::Var(n) if *n > depth => Term::Var(n + by),
            Term::Var(_) => t.clone(),
            Term::Lam(b) => lam(go(b, by, depth + 1)),
            Term::App(f, a) => app(go(f, by, depth), go(a, by, depth)),
        }
    }
    go(t, by, 0)
}

/// What a list cell's head means under a reading: a character code, or
/// the first component of a pair.
enum Head<'a> {
    Char(i64),
    Pair(&'a Term),
}

/// `λz. z x y` → `(x, y)`.
fn cell(t: &Term) -> Option<(&Term, &Term)> {
    let Term::Lam(b) = t else { return None };
    let Term::App(fx, y) = &**b else { return None };
    let Term::App(z, x) = &**fx else { return None };
    (**z == Term::Var(1)).then_some((&**x, &**y))
}

/// `λx.λy.y` / `λx.λy.x` → the bit 1 / 0.
fn as_bit(t: &Term) -> Option<bool> {
    let Term::Lam(b) = t else { return None };
    let Term::Lam(b) = &**b else { return None };
    match **b {
        Term::Var(1) => Some(true),
        Term::Var(2) => Some(false),
        _ => None,
    }
}

fn is_nil(t: &Term) -> bool {
    as_bit(t) == Some(true)
}

/// `bshow`'s byte pattern, exactly as `AIT.lhs` writes it: eight cells
/// whose heads are `λx.λy.v` for *any* variable `v`, then nil, read as
/// `foldr (\b z -> 2*z + 1 - b) 0` over the 0-based indices (first cell
/// most significant). Bits give a byte; other indices give whatever that
/// sum is, which `chr` then has to accept.
fn byte8(mut t: &Term) -> Option<i64> {
    let mut x = 0i64;
    for _ in 0..8 {
        let (h, rest) = cell(t)?;
        let Term::Lam(b) = h else { return None };
        let Term::Lam(b) = &**b else { return None };
        let Term::Var(k) = **b else { return None };
        x = 2 * x + 1 - (i64::from(k) - 1);
        t = rest;
    }
    is_nil(t).then_some(x)
}

/// Write character code `c` the way blam writes `blc run`'s output: codes
/// up to 255 as that raw byte, larger valid code points in UTF-8 (`blc`
/// itself writes every code above 127 in the locale's encoding), and
/// anything `chr` would reject is an error.
fn put_char(c: i64, out: &mut Vec<u8>) -> Result<(), ReadError> {
    match c {
        0..=255 => out.push(c as u8),
        _ => match u32::try_from(c).ok().and_then(char::from_u32) {
            Some(ch) => out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
            None => return Err(ReadError::BadChar(c)),
        },
    }
    Ok(())
}

fn tromp_head(x: &Term) -> Head<'_> {
    match as_bit(x) {
        Some(true) => Head::Char(i64::from(b'1')),
        Some(false) => Head::Char(i64::from(b'0')),
        None => match byte8(x) {
            Some(c) => Head::Char(c),
            None => Head::Pair(x),
        },
    }
}

/// `AIT.lhs`'s `bshow`: the output `blc run` prints for a normal form
/// (without the newline it appends). Bytes come back raw; everything else
/// is ASCII. The one failure is [`ReadError::BadChar`]: a byte pattern
/// whose sum is not a character.
pub fn bshow(t: &Term) -> Result<Vec<u8>, ReadError> {
    let mut out = Vec::new();
    bshow_into(t, &mut out)?;
    Ok(out)
}

fn bshow_into(t: &Term, out: &mut Vec<u8>) -> Result<(), ReadError> {
    enum W<'a> {
        T(&'a Term),
        S(&'static [u8]),
    }
    let mut work = vec![W::T(t)];
    while let Some(w) = work.pop() {
        match w {
            W::S(s) => out.extend_from_slice(s),
            W::T(t) if is_nil(t) => {}
            W::T(t) => match cell(t) {
                Some((x, y)) => match tromp_head(x) {
                    Head::Char(c) => {
                        put_char(c, out)?;
                        work.push(W::T(y));
                    }
                    Head::Pair(x) => {
                        out.push(b'<');
                        work.push(W::S(b">"));
                        work.push(W::T(y));
                        work.push(W::S(b","));
                        work.push(W::T(x));
                    }
                },
                None => {
                    out.push(b'(');
                    out.extend_from_slice(t.to_string().as_bytes());
                    out.push(b')');
                }
            },
        }
    }
    Ok(())
}

/// Which reading a [`Reader`] performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// `blc run`'s [`bshow`]: never fails.
    Tromp,
    /// `uni`'s bit mode, on the normal form of [`uni_decoder`]`(false)`
    /// applied to the output, under its four marker binders: a list of
    /// bits, written as the ASCII characters `0` and `1`.
    UniBits,
    /// `uni`'s byte mode, on [`uni_decoder`]`(true)`'s: a list of bit
    /// lists, each worth at most 255, written as raw bytes.
    UniBytes,
}

/// Why a [`Reader`] stopped short.
#[derive(Debug)]
pub enum ReadError {
    /// Writing the output failed (a closed pipe, for instance).
    Io(io::Error),
    /// The normal form used marker binder `k` (1-based, outermost first).
    Marker(u32),
    /// Under a `uni` dialect: the output is not a list as uni reads one.
    NotAList,
    /// Under [`Dialect::UniBits`]: a list element is not a bit.
    NotABit,
    /// Under [`Dialect::UniBytes`]: a list element is not a list of bits
    /// worth at most 255.
    NotAByte,
    /// Under [`Dialect::Tromp`]: a byte pattern whose value is not a
    /// character (Haskell's `chr` would fail).
    BadChar(i64),
    /// The machine stopped before the normal form was complete.
    Incomplete,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Io(e) => write!(f, "writing the output: {e}"),
            ReadError::Marker(k) => write!(f, "the normal form uses marker binder {k}"),
            ReadError::NotAList => f.write_str("the output is not a list"),
            ReadError::NotABit => f.write_str("an output element is not a bit"),
            ReadError::NotAByte => f.write_str("an output element is not a byte"),
            ReadError::BadChar(c) => {
                write!(f, "an output byte pattern has value {c}, not a character")
            }
            ReadError::Incomplete => f.write_str("the normal form is incomplete"),
        }
    }
}

impl std::error::Error for ReadError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok {
    Lam,
    App,
    Var(u32),
}

/// Rebuilds one subterm from its tokens and says when it is complete.
/// `lams` counts the lambdas open at the cursor.
#[derive(Default)]
struct Builder {
    stack: Vec<Pending>,
    lams: u32,
}

enum Pending {
    Lam,
    App,
    AppArg(Term),
}

impl Builder {
    fn push(&mut self, tok: Tok) -> Option<Term> {
        let mut done = match tok {
            Tok::Lam => {
                self.stack.push(Pending::Lam);
                self.lams += 1;
                return None;
            }
            Tok::App => {
                self.stack.push(Pending::App);
                return None;
            }
            Tok::Var(n) => Term::Var(n),
        };
        loop {
            match self.stack.pop() {
                None => return Some(done),
                Some(Pending::Lam) => {
                    self.lams -= 1;
                    done = lam(done);
                }
                Some(Pending::App) => {
                    self.stack.push(Pending::AppArg(done));
                    return None;
                }
                Some(Pending::AppArg(f)) => done = app(f, done),
            }
        }
    }
}

/// What a frame is reading.
enum Mode {
    /// The opening tokens of a subterm (at most four), until they show it
    /// to be nil, a list cell, or neither.
    Start([Tok; 4], u8),
    /// A cell's head under [`Dialect::Tromp`], as a position in `bshow`'s
    /// patterns.
    Head(Pat),
    /// A subterm that is not a list, kept whole to print (its `(` is out).
    Rest(Builder),
    /// Waiting while the frame above reads this cell's head as the first
    /// component of a pair.
    Pair,
}

/// One `bshow` in progress. The reader keeps a stack of them: one per pair
/// whose first component is still being read, so a pair streams both its
/// components.
struct Frame {
    mode: Mode,
    /// Cells this frame has entered; each stays open until the frame ends.
    cells: u32,
    /// `>`s owed when this frame's subterm ends.
    closers: usize,
}

impl Frame {
    fn new() -> Frame {
        Frame {
            mode: Mode::Start([Tok::Lam; 4], 0),
            cells: 0,
            closers: 0,
        }
    }

    /// λs open at the cursor inside this frame, in O(1).
    fn local(&self) -> u32 {
        self.cells
            + match &self.mode {
                Mode::Start(seen, n) => seen[..*n as usize]
                    .iter()
                    .filter(|&&t| t == Tok::Lam)
                    .count() as u32,
                Mode::Head(p) => p.depth(),
                Mode::Rest(b) => b.lams,
                Mode::Pair => 0,
            }
    }
}

/// `bshow`'s byte pattern as a token template: eight cells
/// `λ @ @ 1 λ λ v` (`v` any variable), then nil `λ λ 1`.
const BYTE_LEN: u8 = 59;

const BYTE_TEMPLATE: [Option<Tok>; 59] = {
    use Tok::*;
    let mut t = [None; 59];
    let cell = [
        Some(Lam),
        Some(App),
        Some(App),
        Some(Var(1)),
        Some(Lam),
        Some(Lam),
        None,
    ];
    let mut i = 0;
    while i < 56 {
        t[i] = cell[i % 7];
        i += 1;
    }
    t[56] = Some(Lam);
    t[57] = Some(Lam);
    t[58] = Some(Var(1));
    t
};

const BYTE_DEPTH: [u8; 60] = {
    let mut d = [0u8; 60];
    let mut i = 0;
    while i < 56 {
        let c = (i / 7) as u8;
        let o = i % 7;
        d[i] = c + (o > 0) as u8 + (o > 4) as u8 + (o > 5) as u8;
        i += 1;
    }
    d[56] = 8;
    d[57] = 9;
    d[58] = 10;
    d[59] = 10;
    d
};

#[inline(always)]
fn byte_template(i: u8) -> Option<Tok> {
    BYTE_TEMPLATE[usize::from(i)]
}

/// λs open after the first `i` tokens of the byte template.
#[inline(always)]
fn byte_depth(i: u8) -> u32 {
    u32::from(BYTE_DEPTH[usize::from(i)])
}

/// How far a cell's head has matched `bshow`'s equations, in their order:
/// a bit `λλ1` / `λλ2`, then the byte pattern; the first token that rules
/// both out makes the head the first component of a pair, at once, as
/// Haskell's pattern match does.
#[derive(Clone, Copy)]
struct Pat {
    /// Tokens consumed.
    i: u8,
    /// The second token: `Lam` for the bit path, `App` for the byte path.
    path: Option<Tok>,
    ks: [u32; 8],
    x: i64,
}

enum PatStep {
    More,
    Char(i64),
    /// Not a bit or a byte: the tokens consumed so far, the last one
    /// included, to replay into the pair's first component.
    Pair(Vec<Tok>),
}

impl Pat {
    #[inline]
    fn new() -> Pat {
        Pat {
            i: 0,
            path: None,
            ks: [0; 8],
            x: 0,
        }
    }

    #[inline]
    fn depth(&self) -> u32 {
        match self.path {
            None => u32::from(self.i),
            Some(Tok::Lam) => 2,
            Some(_) => byte_depth(self.i),
        }
    }

    /// The tokens this pattern has matched, rebuilt.
    fn replay(&self) -> Vec<Tok> {
        match self.path {
            None => vec![Tok::Lam; usize::from(self.i)],
            Some(Tok::Lam) => vec![Tok::Lam, Tok::Lam],
            Some(_) => (0..self.i)
                .map(|i| byte_template(i).unwrap_or_else(|| Tok::Var(self.ks[usize::from(i / 7)])))
                .collect(),
        }
    }

    #[inline]
    fn push_mut(&mut self, tok: Tok) -> PatStep {
        use Tok::*;
        match (self.i, self.path, tok) {
            (0, _, Lam) => {
                self.i = 1;
                PatStep::More
            }
            (1, None, Lam | App) => {
                self.i = 2;
                self.path = Some(tok);
                PatStep::More
            }
            (2, Some(Lam), Var(1)) => PatStep::Char(i64::from(b'1')),
            (2, Some(Lam), Var(2)) => PatStep::Char(i64::from(b'0')),
            (i, Some(App), _) => match (byte_template(i), tok) {
                (Some(want), got) if want == got => {
                    self.i = i + 1;
                    if self.i == BYTE_LEN {
                        PatStep::Char(self.x)
                    } else {
                        PatStep::More
                    }
                }
                (None, Var(k)) => {
                    self.ks[usize::from(i / 7)] = k;
                    self.x = 2 * self.x + 1 - (i64::from(k) - 1);
                    self.i = i + 1;
                    PatStep::More
                }
                _ => {
                    let mut toks = self.replay();
                    toks.push(tok);
                    PatStep::Pair(toks)
                }
            },
            _ => {
                let mut toks = self.replay();
                toks.push(tok);
                PatStep::Pair(toks)
            }
        }
    }
}

/// Where a `uni` dialect's reader stands in the canonical output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Uni {
    /// At a list: `E` or `C head tail`.
    List,
    /// At a list element.
    Elem,
    /// Inside a byte's bit list, its value so far: at a bit, or at the
    /// rest of the list.
    Bit(u64),
    Bits(u64),
    Done,
}

/// Where the output goes, buffered, with a clock for the periodic flush.
struct Out<W: Write> {
    w: W,
    buf: Vec<u8>,
    last: Instant,
}

impl<W: Write> Out<W> {
    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.w.write_all(&self.buf)?;
            self.buf.clear();
        }
        self.last = Instant::now();
        self.w.flush()
    }
}

/// A [`Sink`] that reads the normal form as output while the machine
/// produces it, writing the output to `W`.
///
/// It reads the normal form of `λm₁ … λm_k. M` for `k` *marker* binders
/// given to [`Reader::new`]: the markers are skipped, and if `M` ever uses
/// one, the read stops with [`ReadError::Marker`]. A marker stands for an
/// input value that would be an error if a lazy evaluator ever forced it
/// (Tromp's `run` on a byte that is not `0`/`1`, `runO` reading past the
/// end): a normal-order normal form contains the marker exactly when the
/// value is forced.
///
/// A list cell's head is held until it is complete and then written;
/// pairs `<x,y>` write `x` whole and stream `y`. Output is flushed every
/// 64 KiB and, while the machine runs, at least every 50 ms. A failed
/// write stops the machine (the reader polls as a [`Sink::CAN_ABORT`]
/// sink).
pub struct Reader<W: Write> {
    dialect: Dialect,
    markers: u32,
    // Marker binders not yet seen.
    skip: u32,
    // Bit-level tokenizer: a `0` waiting for its partner, or the `1`s of
    // a variable read so far.
    zero: bool,
    ones: u32,
    // Applications whose spine head has not arrived. A spine headed by a
    // marker is one erroneous node, so nothing may act on these until
    // its head shows whether it is one.
    apps: u32,
    frames: Vec<Frame>,
    // Cells of every frame below the top one: with the top frame's own
    // depth, the λ depth at the cursor, kept in O(1).
    below: u32,
    // Where a `uni` reading stands.
    uni_at: Uni,
    done: bool,
    out: RefCell<Out<W>>,
    polls: Cell<u32>,
    error: RefCell<Option<ReadError>>,
    failed: Cell<bool>,
}

impl<W: Write> Reader<W> {
    pub fn new(dialect: Dialect, markers: u32, w: W) -> Self {
        Reader {
            dialect,
            markers,
            skip: markers,
            zero: false,
            ones: 0,
            apps: 0,
            frames: vec![Frame::new()],
            below: 0,
            uni_at: Uni::List,
            done: false,
            out: RefCell::new(Out {
                w,
                buf: Vec::new(),
                last: Instant::now(),
            }),
            polls: Cell::new(0),
            error: RefCell::new(None),
            failed: Cell::new(false),
        }
    }

    /// Has the whole output been read?
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Flush and hand back the writer, or say why the read stopped short:
    /// a decoding or write error, or [`ReadError::Incomplete`] if the
    /// normal form never finished.
    pub fn finish(self) -> Result<W, ReadError> {
        let mut out = self.out.into_inner();
        let flushed = out.flush();
        if let Some(e) = self.error.borrow_mut().take() {
            return Err(e);
        }
        flushed.map_err(ReadError::Io)?;
        if self.done {
            Ok(out.w)
        } else {
            Err(ReadError::Incomplete)
        }
    }

    fn fail(&mut self, e: ReadError) {
        if !self.failed.get() {
            *self.error.borrow_mut() = Some(e);
            self.failed.set(true);
        }
    }

    #[inline]
    fn emit_char(&mut self, c: i64) {
        let out = self.out.get_mut();
        if let Err(e) = put_char(c, &mut out.buf) {
            self.fail(e);
            return;
        }
        if out.buf.len() >= 1 << 16 {
            if let Err(e) = out.flush() {
                self.fail(ReadError::Io(e));
            }
        }
    }

    #[inline]
    fn emit(&mut self, bytes: &[u8]) {
        let out = self.out.get_mut();
        out.buf.extend_from_slice(bytes);
        let flushed = if out.buf.len() >= 1 << 16 {
            out.flush()
        } else {
            Ok(())
        };
        if let Err(e) = flushed {
            self.fail(ReadError::Io(e));
        }
    }

    fn top(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("a frame while not done")
    }

    fn flush_apps(&mut self) {
        for _ in 0..std::mem::take(&mut self.apps) {
            self.dispatch(Tok::App);
        }
    }

    fn token(&mut self, tok: Tok) {
        if self.failed.get() || self.done {
            return;
        }
        if self.dialect != Dialect::Tromp {
            if tok == Tok::Lam && self.skip > 0 {
                self.skip -= 1;
            } else {
                self.uni(tok);
            }
            return;
        }
        match tok {
            Tok::Lam if self.skip > 0 => self.skip -= 1,
            Tok::App => self.apps += 1,
            Tok::Lam => {
                // A spine headed by a lambda (only in a term that is not a
                // normal form) is no marker's: its applications go first.
                self.flush_apps();
                self.dispatch(tok);
            }
            Tok::Var(n) => {
                if self.markers > 0 {
                    // A variable reaching past every binder of the output
                    // itself is a marker (the output sits directly under
                    // the marker binders).
                    let local = self.below + self.frames.last().map_or(0, Frame::local);
                    if n > local && n - local <= self.markers {
                        return self.marker(self.markers - (n - local) + 1);
                    }
                }
                self.flush_apps();
                self.dispatch(tok);
            }
        }
    }

    /// A marker at the cursor, under `blc run`: the error.
    fn marker(&mut self, level: u32) {
        self.fail(ReadError::Marker(level));
    }

    /// A token of a `uni` reading. The canonical output sits under the four
    /// markers `λE.λC.λT.λF` and is built from them alone, so it has no
    /// lambda and every variable is a marker: a list is `C head tail` (two
    /// pending applications, then `C`) or `E`; a bit `T` (0) or `F` (1), or
    /// `E`, which is uni's integer 0 and so the bit 0.
    fn uni(&mut self, tok: Tok) {
        const E: u32 = 1;
        const C: u32 = 2;
        const T: u32 = 3;
        const F: u32 = 4;
        let bytes = self.dialect == Dialect::UniBytes;
        let bad = match self.uni_at {
            Uni::List => ReadError::NotAList,
            Uni::Elem if !bytes => ReadError::NotABit,
            _ => ReadError::NotAByte,
        };
        let (level, k) = match tok {
            Tok::App => {
                self.apps += 1;
                return;
            }
            Tok::Var(n) if n <= self.markers => {
                (self.markers - n + 1, std::mem::take(&mut self.apps))
            }
            _ => return self.fail(bad),
        };
        self.uni_at = match (self.uni_at, level, k) {
            (Uni::List, E, 0) => {
                self.done = true;
                Uni::Done
            }
            (Uni::List, C, 2) => Uni::Elem,
            (Uni::Elem, T | E | F, 0) if !bytes => {
                self.emit(if level == F { b"1" } else { b"0" });
                Uni::List
            }
            (Uni::Elem, E, 0) => {
                self.emit(&[0]);
                Uni::List
            }
            (Uni::Elem, C, 2) => Uni::Bit(0),
            (Uni::Bit(x), T | E | F, 0) => {
                let x = 2 * x + u64::from(level == F);
                if x > 255 {
                    return self.fail(ReadError::NotAByte);
                }
                Uni::Bits(x)
            }
            (Uni::Bits(x), E, 0) => {
                self.emit(&[x as u8]);
                Uni::List
            }
            (Uni::Bits(x), C, 2) => Uni::Bit(x),
            _ => return self.fail(bad),
        };
    }

    /// Hand one token to the top frame, mutating the active `Mode` in place
    /// on the common `More`/`Start` transitions to avoid copying `Pat`.
    #[inline]
    fn dispatch(&mut self, tok: Tok) {
        if self.failed.get() || self.done {
            return;
        }
        let top = self.top();
        match &mut top.mode {
            Mode::Head(p) => match p.push_mut(tok) {
                PatStep::More => {}
                PatStep::Char(c) => {
                    top.mode = Mode::Start([Tok::Lam; 4], 0);
                    self.emit_char(c);
                }
                PatStep::Pair(toks) => {
                    top.mode = Mode::Pair;
                    top.closers += 1;
                    self.below += top.cells;
                    self.emit(b"<");
                    self.frames.push(Frame::new());
                    for t in toks {
                        self.dispatch(t);
                    }
                }
            },
            Mode::Start(seen, n_ref) => {
                let n = *n_ref;
                seen[usize::from(n)] = tok;
                let next_n = n + 1;
                use Tok::*;
                match &seen[..usize::from(next_n)] {
                    [Lam] | [Lam, Lam] | [Lam, App] | [Lam, App, App] => {
                        *n_ref = next_n;
                    }
                    [Lam, Lam, Var(1)] => self.end_frame(),
                    [Lam, App, App, Var(1)] => {
                        top.cells += 1;
                        top.mode = Mode::Head(Pat::new());
                    }
                    _ => {
                        let copied = *seen;
                        top.mode = Mode::Pair;
                        // Neither nil nor a cell: `bshow`'s last equation,
                        // which writes its `(` before it looks further.
                        let mut b = Builder::default();
                        let mut whole = None;
                        for &t in &copied[..usize::from(next_n)] {
                            whole = b.push(t);
                        }
                        self.emit(b"(");
                        match whole {
                            Some(t) => self.rest(&t),
                            None => self.top().mode = Mode::Rest(b),
                        }
                    }
                }
            }
            Mode::Rest(b) => {
                if let Some(t) = b.push(tok) {
                    self.top().mode = Mode::Pair;
                    self.rest(&t);
                }
            }
            Mode::Pair => unreachable!("a waiting frame is never on top"),
        }
    }

    /// A non-list subterm, complete: the rest of `(term)`.
    fn rest(&mut self, t: &Term) {
        let mut s = t.to_string().into_bytes();
        s.push(b')');
        self.emit(&s);
        self.end_frame();
    }

    /// The top frame's subterm has ended: pay its `>`s, and either finish
    /// or go on to the second component of the pair below.
    fn end_frame(&mut self) {
        let f = self.frames.pop().expect("a frame to end");
        let closers = vec![b'>'; f.closers];
        self.emit(&closers);
        match self.frames.last_mut() {
            None => self.done = true,
            Some(below) => {
                self.below -= below.cells;
                below.mode = Mode::Start([Tok::Lam; 4], 0);
                self.emit(b",");
            }
        }
    }
}

impl<W: Write> std::fmt::Debug for Reader<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader")
            .field("dialect", &self.dialect)
            .field("markers", &self.markers)
            .field("done", &self.is_done())
            .field("failed", &self.failed.get())
            .finish_non_exhaustive()
    }
}

impl<W: Write> Sink for Reader<W> {
    const CAN_ABORT: bool = true;

    #[inline]
    fn zero(&mut self) {
        if self.ones > 0 {
            let n = std::mem::take(&mut self.ones);
            self.token(Tok::Var(n));
        } else if self.zero {
            self.zero = false;
            self.token(Tok::Lam);
        } else {
            self.zero = true;
        }
    }

    #[inline]
    fn one(&mut self) {
        if self.zero {
            self.zero = false;
            self.token(Tok::App);
        } else {
            self.ones += 1;
        }
    }

    #[inline]
    fn lam(&mut self) {
        debug_assert!(!self.zero && self.ones == 0, "a lam between tokens");
        self.token(Tok::Lam);
    }

    #[inline]
    fn app(&mut self) {
        debug_assert!(!self.zero && self.ones == 0, "an app between tokens");
        self.token(Tok::App);
    }

    #[inline]
    fn apps(&mut self, n: usize) {
        debug_assert!(!self.zero && self.ones == 0, "apps between tokens");
        if !self.failed.get() && !self.done {
            self.apps += n as u32;
        }
    }

    #[inline]
    fn var(&mut self, n: u32) {
        debug_assert!(!self.zero && self.ones == 0, "a variable between tokens");
        self.token(Tok::Var(n));
    }

    fn idle(&self) {
        if self.failed.get() {
            return;
        }
        if let Err(e) = self.out.borrow_mut().flush() {
            *self.error.borrow_mut() = Some(ReadError::Io(e));
            self.failed.set(true);
        }
    }

    fn aborted(&self) -> bool {
        if self.failed.get() {
            return true;
        }
        let p = self.polls.get().wrapping_add(1);
        self.polls.set(p);
        // The machines poll every step (KN) or every 256 (lazy); either
        // way, look at the clock only now and then.
        if p & 0xFF == 0 {
            let mut out = self.out.borrow_mut();
            if !out.buf.is_empty() && out.last.elapsed() >= Duration::from_millis(50) {
                if let Err(e) = out.flush() {
                    *self.error.borrow_mut() = Some(ReadError::Io(e));
                    self.failed.set(true);
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blc::enumerate::for_each_closed;

    fn stream(t: &Term, dialect: Dialect, markers: u32) -> Result<Vec<u8>, ReadError> {
        let mut r = Reader::new(dialect, markers, Vec::new());
        for c in t.to_bits().chars() {
            match c {
                '0' => r.zero(),
                _ => r.one(),
            }
        }
        r.finish()
    }

    /// Feed bits the way the machine does: `00`, `01`, and `var(n)`.
    fn stream_tokens(t: &Term, dialect: Dialect) -> Result<Vec<u8>, ReadError> {
        let mut r = Reader::new(dialect, 0, Vec::new());
        let mut work = vec![t];
        while let Some(t) = work.pop() {
            match t {
                Term::Var(n) => r.var(*n),
                Term::Lam(b) => {
                    r.zero();
                    r.zero();
                    work.push(b);
                }
                Term::App(f, a) => {
                    r.zero();
                    r.one();
                    work.push(a);
                    work.push(f);
                }
            }
        }
        r.finish()
    }

    #[test]
    fn bit_and_byte_lists_read_back() {
        let bs = [false, true, true, false];
        let show = |t: &Term| bshow(t).unwrap();
        assert_eq!(show(&bits(&bs, nil())), b"0110");
        assert_eq!(show(&bytes(b"hi\xff", nil())), b"hi\xff");
        assert_eq!(show(&nil()), b"");
        assert_eq!(show(&tru()), b"(\\\\2)");
        // A pair of lists, and a list ending in something else.
        let pair = list([bits(&[true, false], nil())], bits(&[false], nil()));
        assert_eq!(show(&pair), b"<10,0>");
        let odd = bits(&[true], tru());
        assert_eq!(show(&odd), b"1(\\\\2)");
        // Tromp's byte pattern takes any index: eight heads λx.λy.3 (the
        // variable of the cell around them) read as 1 - 2 = -1 each, so the
        // value is -255, which `chr` refuses.
        let raw_cell = |h: Term, t: Term| lam(app(app(var(1), h), t));
        let byte = (0..8).fold(nil(), |t, _| raw_cell(lam(lam(var(3))), t));
        let odd_byte = raw_cell(byte, nil());
        assert!(matches!(bshow(&odd_byte), Err(ReadError::BadChar(-255))));
    }

    #[test]
    fn open_items_are_shifted_under_their_cells() {
        // Under one outer binder, a list whose second item is that binder.
        let l = lam(list([tru(), var(1)], var(1)));
        assert_eq!(
            l,
            lam(lam(app(
                app(var(1), tru()),
                lam(app(app(var(1), var(3)), var(3)))
            )))
        );
    }

    /// The streaming reader agrees with `bshow` on every closed term up to
    /// 18 bits, plus a few long lists — through both ways bits arrive.
    #[test]
    fn streaming_matches_bshow() {
        let mut terms = Vec::new();
        for n in 4..=18 {
            for_each_closed(n, &mut |enc, len| {
                terms.push(crate::parse_all(&crate::blc::wire::enc_to_string(enc, len)).unwrap())
            });
        }
        terms.push(bytes(b"Hello, world!", nil()));
        terms.push(list(
            [bytes(b"ab", nil()), bits(&[true], tru())],
            bits(&[false, false], nil()),
        ));
        for t in &terms {
            match bshow(t) {
                Ok(want) => {
                    assert_eq!(stream(t, Dialect::Tromp, 0).unwrap(), want, "{t}");
                    assert_eq!(stream_tokens(t, Dialect::Tromp).unwrap(), want, "{t}");
                }
                Err(e) => {
                    let got = stream(t, Dialect::Tromp, 0);
                    assert!(
                        matches!(got, Err(ReadError::BadChar(_))),
                        "{t}: {e} vs {got:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn uni_dialects_read_by_application() {
        use crate::classical::lazy::{Lazy, Limits};
        use crate::classical::machine::Pool;
        // `out` under λE.λC.λT.λF, through the decoder, on the lazy machine.
        let decode = |out: Term, bytes: bool| {
            let mut t = app(uni_decoder(bytes), out);
            for _ in 0..4 {
                t = lam(t);
            }
            let mut pool = Pool::new();
            let root = pool.from_term(&t);
            let dialect = if bytes {
                Dialect::UniBytes
            } else {
                Dialect::UniBits
            };
            let mut r = Reader::new(dialect, 4, Vec::new());
            let limits = Limits {
                work: 1_000_000,
                ..Limits::default()
            };
            let _ = Lazy::new().normalize(&pool, root, limits, &mut r);
            r.finish()
        };
        assert_eq!(decode(bits(&[false, true], nil()), false).unwrap(), b"01");
        // An eta-expanded true is the bit 0, as it is to uni.
        let eta = lam(lam(lam(app(var(3), var(1)))));
        assert_eq!(decode(list([eta], nil()), false).unwrap(), b"0");
        assert_eq!(decode(bytes(b"ok", nil()), true).unwrap(), b"ok");
        // A short bit list is a small byte; one worth more than 255 is not.
        let short = list([bits(&[true, false, true], nil())], nil());
        assert_eq!(decode(short, true).unwrap(), [5]);
        let long = list([bits(&[true; 9], nil())], nil());
        assert!(matches!(decode(long, true), Err(ReadError::NotAByte)));
        // Not lists, not bits: a boolean as the whole output, a byte list
        // as a bit, an output that applies the end value (λc.λe. e F F),
        // and one that hands back a list it built itself (λc.λe. 0 0).
        assert!(matches!(decode(tru(), false), Err(ReadError::NotAList)));
        assert!(matches!(
            decode(bytes(b"ok", nil()), false),
            Err(ReadError::NotABit)
        ));
        let end_applied = lam(lam(app(app(var(1), nil()), nil())));
        assert!(matches!(
            decode(end_applied, false),
            Err(ReadError::NotAList)
        ));
        let forged = lam(lam(bits(&[false], nil())));
        assert!(matches!(decode(forged, false), Err(ReadError::NotAList)));
    }

    /// The output written before a marker stops the read is exactly
    /// what `blc run` writes before its error: `bshow` writes `(` and `<`
    /// as soon as a pattern fails, and a marker-headed spine is one
    /// erroneous node, met at its first token. Each case is `λm. M`.
    #[test]
    fn output_before_a_marker_is_trompian() {
        let raw_cell = |h: Term, t: Term| lam(app(app(var(1), h), t));
        let read = |body: Term| {
            let mut buf = Vec::new();
            let mut r = Reader::new(Dialect::Tromp, 1, &mut buf);
            for c in lam(body).to_bits().chars() {
                if c == '0' {
                    r.zero()
                } else {
                    r.one()
                }
            }
            let e = r.finish().map(|_| ()).unwrap_err();
            assert!(matches!(e, ReadError::Marker(1)), "{e}");
            buf
        };
        // m itself, m applied, and λλm: nothing is written.
        assert_eq!(read(var(1)), b"");
        assert_eq!(read(lam(app(var(2), var(1)))), b"");
        assert_eq!(read(lam(lam(var(3)))), b"");
        // A bit, then λλλm: not a list, so `(` goes out first.
        assert_eq!(read(raw_cell(tru(), lam(lam(lam(var(5)))))), b"0(");
        // A head that is no bit or byte opens a pair at once.
        assert_eq!(read(raw_cell(lam(lam(lam(var(5)))), nil())), b"<(");
    }

    #[test]
    fn markers_stop_the_read() {
        // λm. <cell 0, then m>: the marker is reached after one bit.
        let t = lam(list([tru()], var(1)));
        let mut r = Reader::new(Dialect::Tromp, 1, Vec::new());
        for c in t.to_bits().chars() {
            if c == '0' {
                r.zero()
            } else {
                r.one()
            }
        }
        assert!(matches!(r.finish(), Err(ReadError::Marker(1))));
        // A marker binder the body never uses is invisible.
        let t = lam(bits(&[true], nil()));
        assert_eq!(stream(&t, Dialect::Tromp, 1).unwrap(), b"1");
    }
}
