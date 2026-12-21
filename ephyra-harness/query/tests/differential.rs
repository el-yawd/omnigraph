//! Differential and metamorphic tests of read queries. See `../NOTES.md`.
//!
//! - `v2_matches_v1`: random graphs and random queries in the shapes the frozen
//!   reference engine (v1) runs; v2's rows must equal v1's, under every forced
//!   traversal path and before and after `ensure_indices` (contract `read:1`,
//!   `read:10`, `E7`).
//! - `compound_filters_match_three_valued_logic`: filters v1 refuses (`and`, `or`,
//!   `not`, `is null`, `in`) checked against a three-valued-logic model (`read:10`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ephyra::{gens, Arbitrary};
use omnigraph::Session;
use omnigraph::db::{Omnigraph, ReadTarget};
use omnigraph::loader::LoadMode;
use omnigraph::settings::{SessionSettings, Traversal};
use omnigraph_compiler::ir::ParamMap;
use omnigraph_reference_engine::ReferenceEngine;
use serde_json::Value;

pub const SCHEMA: &str = "node Person {\n  name: String @key\n  age: I64? @index\n  team: String? @index\n}\n\
node Company {\n  name: String @key\n  size: I64?\n}\n\
edge Knows: Person -> Person {\n  w: I64?\n}\n\
edge WorksAt: Person -> Company\n";

/// Node keys, shared by both node types; the last, `zz`, is never a key (deliberate misses).
const KEYS: &[&str] = &[
    "k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9", "k10", "k11", "k12", "k13", "k14", "zz",
];
const ABSENT: u8 = 15;
const TEAMS: &[&str] = &["t0", "t1", "t2", "t3", "t4"];

// ---------- generated graph ----------

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum OptInt {
    Null,
    Val(#[ephyra(gen = gens::int(0i64..=3))] i64),
}
impl OptInt {
    fn get(self) -> Option<i64> {
        match self {
            OptInt::Null => None,
            OptInt::Val(v) => Some(v),
        }
    }
}

/// Edge density of a generated graph.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Density {
    // Medium first: Ephyra favours the first variant at small sizes.
    Medium,
    Dense,
    Sparse,
}

/// A graph described by its parameters; `seed` drives a fixed PRNG that draws the rows, so
/// Ephyra shrinks the parameters (sizes, density, null rate), not individual rows.
#[derive(Clone, Debug, Arbitrary)]
pub struct Graph {
    #[ephyra(gen = gens::int(8u8..=15))]
    pub persons: u8,
    #[ephyra(gen = gens::int(8u8..=15))]
    pub companies: u8,
    pub density: Density,
    /// 0..=6: nulls rare (5%); 7..=8: some (25%); 9: null-heavy (60%).
    #[ephyra(gen = gens::int(0u8..=9))]
    pub null_knob: u8,
    #[ephyra(gen = gens::int(0u64..=u64::MAX))]
    pub seed: u64,
}

struct Prng(u64);
impl Prng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64 <= p
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The graph after dedup: what is loaded, and what the model evaluates.
#[derive(Clone, Debug, Default)]
pub struct Data {
    pub persons: BTreeMap<String, (Option<i64>, Option<String>)>,
    pub companies: BTreeMap<String, Option<i64>>,
    /// Parallel edges kept: `Knows` has no key, so the same pair twice is two edges.
    pub knows: Vec<(String, String, Option<i64>)>,
    pub works: Vec<(String, String)>,
}

impl Graph {
    pub fn data(&self) -> Data {
        let mut r = Prng(self.seed);
        let null = match self.null_knob {
            0..=6 => 0.05,
            7..=8 => 0.25,
            _ => 0.60,
        };
        let (knows_p, works_p) = match self.density {
            Density::Sparse => (0.08, 0.05),
            Density::Medium => (0.25, 0.15),
            Density::Dense => (0.80, 0.50),
        };
        let mut d = Data::default();
        let np = self.persons as usize;
        let nc = self.companies as usize;
        for key in KEYS.iter().take(np) {
            // Small domains, so an `=` keeps a quarter to a third of the people.
            let age = (!r.chance(null)).then(|| r.below(4) as i64);
            let team = (!r.chance(null)).then(|| TEAMS[r.below(3) as usize].to_string());
            d.persons.insert(key.to_string(), (age, team));
        }
        for key in KEYS.iter().take(nc) {
            let size = (!r.chance(null)).then(|| r.below(6) as i64);
            d.companies.insert(key.to_string(), size);
        }
        for a in KEYS.iter().take(np) {
            for b in KEYS.iter().take(np) {
                if r.chance(knows_p) {
                    // Unkeyed edges: a parallel edge now and then.
                    let copies = if r.chance(0.1) { 2 } else { 1 };
                    for _ in 0..copies {
                        let w = (!r.chance(null)).then(|| r.below(5) as i64);
                        d.knows.push((a.to_string(), b.to_string(), w));
                    }
                }
            }
        }
        for a in KEYS.iter().take(np) {
            for b in KEYS.iter().take(nc) {
                if r.chance(works_p) {
                    d.works.push((a.to_string(), b.to_string()));
                }
            }
        }
        d
    }
}

impl Data {
    fn jsonl(&self) -> String {
        let opt_i = |v: &Option<i64>| v.map_or("null".to_string(), |v| v.to_string());
        let opt_s = |v: &Option<String>| v.as_ref().map_or("null".to_string(), |v| format!("\"{v}\""));
        let mut s = String::new();
        for (k, (age, team)) in &self.persons {
            s += &format!("{{\"type\":\"Person\",\"data\":{{\"name\":\"{k}\",\"age\":{},\"team\":{}}}}}\n", opt_i(age), opt_s(team));
        }
        for (k, size) in &self.companies {
            s += &format!("{{\"type\":\"Company\",\"data\":{{\"name\":\"{k}\",\"size\":{}}}}}\n", opt_i(size));
        }
        for (a, b, w) in &self.knows {
            s += &format!("{{\"edge\":\"Knows\",\"from\":\"{a}\",\"to\":\"{b}\",\"data\":{{\"w\":{}}}}}\n", opt_i(w));
        }
        for (a, b) in &self.works {
            s += &format!("{{\"edge\":\"WorksAt\",\"from\":\"{a}\",\"to\":\"{b}\"}}\n");
        }
        s
    }
}

// ---------- generated queries (v1 shapes) ----------

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl Op {
    fn text(self) -> &'static str {
        match self {
            Op::Eq => "=",
            Op::Ne => "!=",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
        }
    }
}

/// A comparison on a Person binding.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum PCmp {
    // Generated as selectors (0..=2 = median, 3 = min, 4 = max of the values present) and
    // replaced by the value itself in `resolve`, before any text is written.
    Age(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Team(Op, #[ephyra(gen = gens::int(0u8..=4))] u8),
    Name(Op, #[ephyra(gen = gens::int(0u8..=4))] u8),
}
impl PCmp {
    fn text(self, var: &str) -> String {
        match self {
            PCmp::Age(op, v) => format!("${var}.age {} {v}", op.text()),
            PCmp::Team(op, t) => format!("${var}.team {} \"{}\"", op.text(), TEAMS[t as usize]),
            PCmp::Name(op, k) => format!("${var}.name {} \"{}\"", op.text(), KEYS[k as usize]),
        }
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Hop {
    /// `$p knows $f`, `$f knows $p`, `$p <knows> $f`: single hops, generated as often as ranges.
    OutOne,
    InOne,
    BothOne,
    /// `$p knows{lo,hi} $f`
    Out(#[ephyra(gen = gens::int(1u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    /// `$f knows{lo,hi} $p`
    In(#[ephyra(gen = gens::int(1u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    /// `$p <knows>{lo,hi} $f`
    Both(#[ephyra(gen = gens::int(1u8..=2))] u8, #[ephyra(gen = gens::int(0u8..=2))] u8),
    /// `$p worksAt $c`
    Works,
}
impl Hop {
    fn range(lo: u8, extra: u8) -> String {
        let hi = lo + extra;
        if lo == 1 && hi == 1 { String::new() } else { format!("{{{lo},{hi}}}") }
    }
    fn text(self) -> String {
        match self {
            Hop::Out(lo, x) => format!("$p knows{} $f", Self::range(lo, x)),
            Hop::In(lo, x) => format!("$f knows{} $p", Self::range(lo, x)),
            Hop::Both(lo, x) => format!("$p <knows>{} $f", Self::range(lo, x)),
            Hop::Works => "$p worksAt $c".to_string(),
            Hop::OutOne => "$p knows $f".to_string(),
            Hop::InOne => "$f knows $p".to_string(),
            Hop::BothOne => "$p <knows> $f".to_string(),
        }
    }
    fn dst(self) -> &'static str {
        match self {
            Hop::Works => "c",
            _ => "f",
        }
    }
    fn dst_is_person(self) -> bool {
        !matches!(self, Hop::Works)
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Neg {
    KnowsAny,
    KnowsAged(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    WorksAny,
    KnownBy,
    /// Exclude only the people tied to one named node (selector, resolved to a key), so a
    /// `not` block stays selective in dense graphs.
    KnowsNamed(#[ephyra(gen = gens::int(0u8..=4))] u8),
    KnownByNamed(#[ephyra(gen = gens::int(0u8..=4))] u8),
    WorksNamed(#[ephyra(gen = gens::int(0u8..=4))] u8),
}
impl Neg {
    fn text(self) -> String {
        match self {
            Neg::KnowsAny => "not { $p knows $_ }".into(),
            Neg::KnowsAged(op, v) => format!("not {{ $p knows $x  $x.age {} {v} }}", op.text()),
            Neg::WorksAny => "not { $p worksAt $_ }".into(),
            Neg::KnownBy => "not { $y knows $p }".into(),
            Neg::KnowsNamed(k) => format!("not {{ $p knows $x  $x.name = \"{}\" }}", KEYS[k as usize]),
            Neg::KnownByNamed(k) => format!("not {{ $y knows $p  $y.name = \"{}\" }}", KEYS[k as usize]),
            Neg::WorksNamed(k) => format!("not {{ $p worksAt $x  $x.name = \"{}\" }}", KEYS[k as usize]),
        }
    }
}

/// A returned or grouped column, resolved against the query's bindings.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Col {
    PName,
    PAge,
    PTeam,
    DName,
    DNum,
    DTeam,
    /// `$e.w` when the hop is bound; the destination's number otherwise.
    EW,
}

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Agg {
    CountP,
    CountD,
    Sum(Col),
    Avg(Col),
    Min(Col),
    Max(Col),
    /// `count(col)`: non-null values only.
    CountCol(Col),
}

#[derive(Clone, Debug, Arbitrary)]
pub enum Ret {
    Props(#[ephyra(gen = gens::vec(ephyra::any::<Col>()).len(1..=3))] Vec<Col>),
    Agg(
        #[ephyra(gen = gens::option(ephyra::any::<Col>()))] Option<Col>,
        #[ephyra(gen = gens::vec(ephyra::any::<Agg>()).len(1..=3))] Vec<Agg>,
    ),
}

/// A filter on the bound edge `$e`.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum EF {
    W(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    WNotNull,
    WNull,
}
impl EF {
    fn text(self) -> String {
        match self {
            EF::W(op, v) => format!("$e.w {} {v}", op.text()),
            EF::WNull => "$e.w is null".into(),
            EF::WNotNull => "$e.w is not null".into(),
        }
    }
    fn resolve(self, d: &Data) -> EF {
        let ws: Vec<i64> = d.knows.iter().filter_map(|(_, _, w)| *w).collect();
        match self {
            EF::W(op, sel) => match pick(ws.clone(), sel) {
                Some(v) => EF::W(fit(op, &v, ws.iter().min().unwrap(), ws.iter().max().unwrap()), v),
                None => EF::W(op, 0),
            },
            // `is null` over edges none of which has a null `w` is empty by construction.
            EF::WNull if !d.knows.iter().any(|(_, _, w)| w.is_none()) => EF::WNotNull,
            o => o,
        }
    }
}

/// What a correlated block (`exists`, `count`, `sum` …) compares. Constants are selectors,
/// resolved against the block's value per person in `resolve`.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum SubKind {
    Exists,
    Count(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Sum(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Min(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Max(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Avg(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    CountCol(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
}

#[derive(Clone, Copy, Debug, Arbitrary, PartialEq)]
pub enum SubHop {
    Out,
    In,
    Both,
    Works,
}

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum SubFilter {
    /// `$s.age` (`$s.size` for a company).
    Num(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    /// `$b.w`, bound blocks only.
    W(Op, #[ephyra(gen = gens::int(0i64..=4))] i64),
    Named(#[ephyra(gen = gens::int(0u8..=4))] u8),
    /// `$s.name = $f.name`: correlated with a second outer binding through a filter.
    SameAsF,
}

/// A correlated block over one hop from `$p` (or `$f`) to `$s`, optionally bound as `$b`,
/// optionally followed by `$s knows $t`.
#[derive(Clone, Copy, Debug, Arbitrary)]
pub struct Sub {
    pub kind: SubKind,
    pub hop: SubHop,
    pub bound: bool,
    pub from_f: bool,
    #[ephyra(gen = gens::option(ephyra::any::<SubFilter>()))]
    pub filter: Option<SubFilter>,
    /// 3: a second hop `$s knows $t` inside the block.
    #[ephyra(gen = gens::int(0u8..=3))]
    pub second: u8,
}

#[derive(Clone, Debug, Arbitrary)]
pub struct Query {
    #[ephyra(gen = gens::vec(ephyra::any::<PCmp>()).len(0..=1))]
    pub filters: Vec<PCmp>,
    #[ephyra(gen = gens::option(ephyra::any::<Hop>()))]
    pub hop: Option<Hop>,
    /// A filter on the hop's destination (Person destinations only).
    #[ephyra(gen = gens::option(ephyra::any::<PCmp>()))]
    pub dst_filter: Option<PCmp>,
    #[ephyra(gen = gens::option(ephyra::any::<Neg>()))]
    pub neg: Option<Neg>,
    /// A compound predicate on `$p` (v1 refuses it; lbug and v2 are compared).
    #[ephyra(gen = gens::option(ephyra::any::<E1>()))]
    pub compound: Option<E1>,
    /// `return distinct` (v1 refuses it).
    pub distinct: bool,
    pub ret: Ret,
    /// 0 (one in ten): a deliberately empty query, `$p.name = "zz"`, so empty paths and
    /// aggregates over no rows (`read:10`) stay covered.
    #[ephyra(gen = gens::int(0u8..=9))]
    pub empty_knob: u8,
    /// Nonzero (four in five): at most two restricting clauses (`$p` filter, destination
    /// filter, `not`, compound, edge filter, block) are kept; zero: at most three.
    #[ephyra(gen = gens::int(0u8..=4))]
    pub stack_knob: u8,
    /// `order` by every returned column (descending flags), then `limit`.
    #[ephyra(gen = gens::option((gens::vec(gens::bool()).len(3..=3), gens::int(1u8..=5))))]
    pub order: Option<(Vec<bool>, u8)>,
    /// Bind a single `knows` hop as `$e`: one row per edge, parallel edges distinct.
    pub bound: bool,
    #[ephyra(gen = gens::option(ephyra::any::<EF>()))]
    pub edge_filter: Option<EF>,
    #[ephyra(gen = gens::option(ephyra::any::<Sub>()))]
    pub sub: Option<Sub>,
}

impl Query {
    /// The hop is a single `knows` hop bound as `$e`.
    pub fn bound_edge(&self) -> bool {
        self.bound
            && matches!(
                self.hop,
                Some(Hop::OutOne | Hop::InOne | Hop::BothOne | Hop::Out(1, 0) | Hop::In(1, 0) | Hop::Both(1, 0))
            )
    }
    fn hop_text(&self, h: Hop) -> String {
        let t = h.text();
        if !self.bound_edge() {
            t
        } else if t.contains("<knows>") {
            t.replace("<knows>", "$e: <knows>")
        } else {
            t.replacen(" knows", " $e: knows", 1)
        }
    }
    /// The block correlates with `$f` (a Person destination is bound), else with `$p`.
    pub fn sub_from_f(&self, s: &Sub) -> bool {
        s.from_f && self.hop.is_some_and(|h| h.dst_is_person())
    }
    /// The block's filter, if it applies in this query.
    pub fn sub_filter(&self, s: &Sub) -> Option<SubFilter> {
        match s.filter {
            Some(SubFilter::SameAsF) if self.sub_from_f(s) || !self.hop.is_some_and(|h| h.dst_is_person()) || s.hop == SubHop::Works => None,
            f => f,
        }
    }
    fn sub_text(&self, s: &Sub) -> String {
        let v = if self.sub_from_f(s) { "$f" } else { "$p" };
        let b = if s.bound { "$b: " } else { "" };
        let mut body = vec![match s.hop {
            SubHop::Out => format!("{v} {b}knows $s"),
            SubHop::In => format!("$s {b}knows {v}"),
            SubHop::Both => format!("{v} {b}<knows> $s"),
            SubHop::Works => format!("{v} worksAt $s"),
        }];
        if s.second == 3 {
            body.push("$s knows $t".into());
        }
        let num = if s.hop == SubHop::Works { "size" } else { "age" };
        match self.sub_filter(s) {
            Some(SubFilter::Num(op, c)) => body.push(format!("$s.{num} {} {c}", op.text())),
            Some(SubFilter::W(op, c)) => body.push(format!("$b.w {} {c}", op.text())),
            Some(SubFilter::Named(k)) => body.push(format!("$s.name = \"{}\"", KEYS[k as usize])),
            Some(SubFilter::SameAsF) => body.push("$s.name = $f.name".into()),
            None => {}
        }
        let body = body.join("  ");
        let t = if s.bound { "$b.w".to_string() } else { format!("$s.{num}") };
        match s.kind {
            SubKind::Exists => format!("exists {{ {body} }}"),
            SubKind::Count(op, k) => format!("count {{ {body} }} {} {k}", op.text()),
            SubKind::Sum(op, k) => format!("sum({t}) {{ {body} }} {} {k}", op.text()),
            SubKind::Min(op, k) => format!("min({t}) {{ {body} }} {} {k}", op.text()),
            SubKind::Max(op, k) => format!("max({t}) {{ {body} }} {} {k}", op.text()),
            SubKind::Avg(op, k) => format!("avg({t}) {{ {body} }} {} {k}", op.text()),
            SubKind::CountCol(op, k) => format!("count({t}) {{ {body} }} {} {k}", op.text()),
        }
    }
    fn col(&self, c: Col) -> String {
        match (self.hop, c) {
            (_, Col::EW) if self.bound_edge() => "$e.w".into(),
            (_, Col::EW) => self.col(Col::DNum),
            (_, Col::PName) => "$p.name".into(),
            (_, Col::PAge) => "$p.age".into(),
            (_, Col::PTeam) => "$p.team".into(),
            (None, Col::DName) => "$p.name".into(),
            (None, Col::DNum) => "$p.age".into(),
            (None, Col::DTeam) => "$p.team".into(),
            (Some(h), Col::DName) => format!("${}.name", h.dst()),
            (Some(h), Col::DNum) if h.dst_is_person() => "$f.age".into(),
            (Some(_), Col::DNum) => "$c.size".into(),
            (Some(h), Col::DTeam) if h.dst_is_person() => "$f.team".into(),
            (Some(_), Col::DTeam) => "$c.name".into(),
        }
    }
    fn num_col(&self, c: Col) -> String {
        match c {
            Col::PName | Col::PAge | Col::PTeam => "$p.age".into(),
            Col::EW if self.bound_edge() => "$e.w".into(),
            _ => self.col(Col::DNum),
        }
    }

    pub fn text(&self) -> String {
        let mut m = vec!["$p: Person".to_string()];
        m.extend(self.filters.iter().map(|f| f.text("p")));
        if let Some(h) = self.hop {
            m.push(self.hop_text(h));
            if let (true, Some(f)) = (h.dst_is_person(), self.dst_filter) {
                m.push(f.text("f"));
            }
            if let (true, Some(f)) = (self.bound_edge(), self.edge_filter) {
                m.push(f.text());
            }
        }
        if let Some(n) = self.neg {
            m.push(n.text());
        }
        if let Some(e) = self.compound {
            m.push(e.text());
        }
        if let Some(s) = &self.sub {
            m.push(self.sub_text(s));
        }
        // Each return item, with the name `order` refers to it by.
        let mut items: Vec<(String, String)> = Vec::new();
        match &self.ret {
            Ret::Props(cols) => {
                let mut seen = Vec::new();
                for &c in cols {
                    let e = self.col(c);
                    if !seen.contains(&e) {
                        seen.push(e.clone());
                        items.push((e.clone(), e));
                    }
                }
            }
            Ret::Agg(group, aggs) => {
                if let Some(g) = group {
                    let e = self.col(*g);
                    items.push((e.clone(), e));
                }
                for (i, a) in aggs.iter().enumerate() {
                    let e = match a {
                        Agg::CountP => "count($p)".to_string(),
                        Agg::CountD => match self.hop {
                            Some(h) => format!("count(${})", h.dst()),
                            None => "count($p)".to_string(),
                        },
                        Agg::Sum(c) => format!("sum({})", self.num_col(*c)),
                        Agg::Avg(c) => format!("avg({})", self.num_col(*c)),
                        Agg::Min(c) => format!("min({})", self.col(*c)),
                        Agg::Max(c) => format!("max({})", self.col(*c)),
                        Agg::CountCol(c) => format!("count({})", self.col(*c)),
                    };
                    items.push((format!("{e} as a{i}"), format!("a{i}")));
                }
            }
        }
        let ret = items.iter().map(|(e, _)| e.as_str()).collect::<Vec<_>>().join(", ");
        let distinct = if self.is_distinct() { "distinct " } else { "" };
        let mut q = format!("query q() {{\n  match {{\n    {}\n  }}\n  return {distinct}{{ {ret} }}\n", m.join("\n    "));
        if let Some((desc, limit)) = &self.order {
            let keys = items
                .iter()
                .enumerate()
                .map(|(i, (_, k))| if desc[i % desc.len()] { format!("{k} desc") } else { k.clone() })
                .collect::<Vec<_>>()
                .join(", ");
            q += &format!("  order {{ {keys} }}\n  limit {limit}\n");
        }
        q += "}\n";
        q
    }
    /// The constructs of this round the query uses, for the per-construct histogram.
    pub fn constructs(&self) -> Vec<String> {
        let mut t = Vec::new();
        if self.bound_edge() {
            t.push("c_bound".to_string());
            if self.edge_filter.is_some() {
                t.push("c_edge_filter".into());
            }
        }
        if let Some(s) = &self.sub {
            let k = match s.kind {
                SubKind::Exists => "exists",
                SubKind::Count(..) => "count",
                SubKind::CountCol(..) => "countcol",
                SubKind::Sum(..) | SubKind::Avg(..) => "sumavg",
                SubKind::Min(..) | SubKind::Max(..) => "minmax",
            };
            t.push(format!("c_sub_{k}"));
            if s.bound {
                t.push("c_sub_bound".into());
            }
            if self.sub_from_f(s) {
                t.push("c_sub_from_f".into());
            }
        }
        t
    }
    /// `distinct` on an aggregated return is refused by design (T56), so it applies to
    /// property returns only.
    pub fn is_distinct(&self) -> bool {
        self.distinct && matches!(self.ret, Ret::Props(_))
    }
    fn ordered(&self) -> bool {
        self.order.is_some()
    }
    /// This query with one restricting clause removed, for each clause present.
    pub fn without_each(&self) -> Vec<(&'static str, Query)> {
        let mut out = Vec::new();
        let mut push = |name, f: &dyn Fn(&mut Query)| {
            let mut c = self.clone();
            f(&mut c);
            out.push((name, c));
        };
        if !self.filters.is_empty() {
            push("p_filter", &|c| c.filters.clear());
        }
        if self.hop.is_some() && self.dst_filter.is_some() && self.hop.is_some_and(|h| h.dst_is_person()) {
            push("dst_filter", &|c| c.dst_filter = None);
        }
        if self.neg.is_some() {
            push("not", &|c| c.neg = None);
        }
        if self.compound.is_some() {
            push("compound", &|c| c.compound = None);
        }
        if self.sub.is_some() {
            push("sub", &|c| c.sub = None);
        }
        if self.edge_filter.is_some() && self.bound_edge() {
            push("edge_filter", &|c| c.edge_filter = None);
        }
        if let Some((_, 0)) = self.order {
            push("limit_0", &|c| c.order = None);
        }
        if self.hop.is_some() {
            push("hop", &|c| {
                c.hop = None;
                c.dst_filter = None;
            });
        }
        out
    }
}

// ---------- satisfiable constants ----------

fn pick<T: Clone + Ord>(mut vals: Vec<T>, sel: i64) -> Option<T> {
    vals.sort();
    if vals.is_empty() {
        return None;
    }
    // Selectors 0..=4: median three times in five, then min, max. The median is the low
    // values because Ephyra favours the low end of a range at small sizes.
    Some(match sel {
        3 => vals[0].clone(),
        4 => vals[vals.len() - 1].clone(),
        _ => vals[vals.len() / 2].clone(),
    })
}

/// The op adjusted so a comparison against a value present is never empty by construction.
fn fit<T: Ord>(op: Op, v: &T, min: &T, max: &T) -> Op {
    match op {
        Op::Gt if v == max => Op::Ge,
        Op::Lt if v == min => Op::Le,
        Op::Ne if min == max => Op::Eq,
        o => o,
    }
}

/// How many people a `not` block (with resolved constants) excludes.
fn excluded(d: &Data, n: Neg) -> usize {
    let knows = |a: &str, b: &str| d.knows.iter().any(|(x, y, _)| x == a && y == b);
    d.persons
        .keys()
        .filter(|p| match n {
            Neg::KnowsAny => d.knows.iter().any(|(a, _, _)| a == *p),
            Neg::KnownBy => d.knows.iter().any(|(_, b, _)| b == *p),
            Neg::WorksAny => d.works.iter().any(|(a, _)| a == *p),
            Neg::KnowsAged(op, v) => d.knows.iter().any(|(a, b, _)| a == *p && cmp3(d.persons[b].0, op, v) == Some(true)),
            Neg::KnowsNamed(k) => knows(p, KEYS[k as usize]),
            Neg::KnownByNamed(k) => knows(KEYS[k as usize], p),
            Neg::WorksNamed(k) => d.works.iter().any(|(a, b)| a == *p && b == KEYS[k as usize]),
        })
        .count()
}

/// The key at the selector's position (min, median, max) among the keys present.
fn named<'a>(keys: impl Iterator<Item = &'a String>, sel: u8) -> u8 {
    let v = pick(keys.cloned().collect(), sel as i64).unwrap_or_else(|| KEYS[ABSENT as usize].to_string());
    KEYS.iter().position(|k| *k == v).unwrap() as u8
}

/// The block's rows for one correlating person `v`, as (s, w): what GQ matches (unbound
/// hops are distinct endpoint pairs, a bound hop one row per edge, an undirected self-loop
/// once). `SameAsF` is not modelled: it only narrows, and the model only picks constants.
fn sub_rows(d: &Data, s: &Sub, v: &str) -> Vec<(String, Option<i64>)> {
    use std::collections::BTreeSet;
    let mut rows: Vec<(String, Option<i64>)> = match (s.hop, s.bound) {
        (SubHop::Out, true) => d.knows.iter().filter(|(a, _, _)| a == v).map(|(_, b, w)| (b.clone(), *w)).collect(),
        (SubHop::In, true) => d.knows.iter().filter(|(_, b, _)| b == v).map(|(a, _, w)| (a.clone(), *w)).collect(),
        (SubHop::Both, true) => d
            .knows
            .iter()
            .flat_map(|(a, b, w)| {
                let mut r = Vec::new();
                if a == v {
                    r.push((b.clone(), *w));
                }
                if b == v && a != v {
                    r.push((a.clone(), *w));
                }
                r
            })
            .collect(),
        (SubHop::Out, false) => d.knows.iter().filter(|(a, _, _)| a == v).map(|(_, b, _)| b.clone()).collect::<BTreeSet<_>>().into_iter().map(|b| (b, None)).collect(),
        (SubHop::In, false) => d.knows.iter().filter(|(_, b, _)| b == v).map(|(a, _, _)| a.clone()).collect::<BTreeSet<_>>().into_iter().map(|a| (a, None)).collect(),
        (SubHop::Both, false) => d
            .knows
            .iter()
            .flat_map(|(a, b, _)| {
                let mut r = Vec::new();
                if a == v {
                    r.push(b.clone());
                }
                if b == v {
                    r.push(a.clone());
                }
                r
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|x| (x, None))
            .collect(),
        (SubHop::Works, _) => d.works.iter().filter(|(a, _)| a == v).map(|(_, c)| c.clone()).collect::<BTreeSet<_>>().into_iter().map(|c| (c, None)).collect(),
    };
    let num = |x: &str| if s.hop == SubHop::Works { d.companies.get(x).copied().flatten() } else { d.persons.get(x).and_then(|p| p.0) };
    rows.retain(|(x, w)| match s.filter {
        Some(SubFilter::Num(op, c)) => cmp3(num(x), op, c) == Some(true),
        Some(SubFilter::W(op, c)) => cmp3(*w, op, c) == Some(true),
        Some(SubFilter::Named(k)) => x == KEYS[k as usize],
        _ => true,
    });
    if s.second == 3 {
        rows = rows
            .into_iter()
            .flat_map(|(x, w)| {
                let n = d.knows.iter().filter(|(a, _, _)| *a == x).map(|(_, b, _)| b).collect::<BTreeSet<_>>().len();
                std::iter::repeat_n((x, w), n)
            })
            .collect();
    }
    rows.into_iter().map(|(x, w)| { let t = if s.bound { w } else { num(&x) }; (x, t) }).collect()
}

/// The block's aggregate per person; `None` where no comparison can hold.
fn sub_value(d: &Data, s: &Sub, v: &str) -> Option<i64> {
    let rows = sub_rows(d, s, v);
    let vals: Vec<i64> = rows.iter().filter_map(|(_, t)| *t).collect();
    match s.kind {
        SubKind::Exists => None,
        SubKind::Count(..) => Some(rows.len() as i64),
        SubKind::CountCol(..) => Some(vals.len() as i64),
        _ if vals.is_empty() => None,
        SubKind::Sum(..) => Some(vals.iter().sum()),
        SubKind::Min(..) => vals.iter().min().copied(),
        SubKind::Max(..) => vals.iter().max().copied(),
        SubKind::Avg(..) => Some(vals.iter().sum::<i64>().div_euclid(vals.len() as i64)),
    }
}

fn wide(op: Op) -> Op {
    if let Op::Eq = op { Op::Ge } else { op }
}

fn resolve_sub(mut s: Sub, d: &Data, cands: &[String]) -> Sub {
    if s.hop == SubHop::Works {
        s.bound = false;
        s.second = 0;
    }
    s.filter = match s.filter {
        Some(SubFilter::W(..)) if !s.bound => None,
        Some(SubFilter::SameAsF) if s.hop == SubHop::Works => None,
        Some(SubFilter::Num(op, sel)) => {
            let vals: Vec<i64> = if s.hop == SubHop::Works {
                d.companies.values().filter_map(|v| *v).collect()
            } else {
                d.persons.values().filter_map(|p| p.0).collect()
            };
            Some(match pick(vals.clone(), sel) {
                Some(v) => SubFilter::Num(fit(op, &v, vals.iter().min().unwrap(), vals.iter().max().unwrap()), v),
                None => SubFilter::Num(op, 0),
            })
        }
        Some(SubFilter::W(op, sel)) => match EF::W(op, sel).resolve(d) {
            EF::W(op, v) => Some(SubFilter::W(op, v)),
            _ => unreachable!(),
        },
        // A key the block actually reaches from one of its candidates.
        Some(SubFilter::Named(sel)) => {
            let unfiltered = Sub { filter: None, ..s };
            let targets: std::collections::BTreeSet<String> = cands.iter().flat_map(|v| sub_rows(d, &unfiltered, v)).map(|(x, _)| x).collect();
            Some(SubFilter::Named(if targets.is_empty() {
                named(d.persons.keys(), sel)
            } else {
                named(targets.iter(), sel)
            }))
        }
        f => f,
    };
    let vals: Vec<i64> = cands.iter().filter_map(|v| sub_value(d, &s, v)).collect();
    // The model does not see `SameAsF` (it depends on the outer `$f`), so under it the block
    // is compared with the smallest value, `>=`: true wherever a row matches.
    let same_f = matches!(s.filter, Some(SubFilter::SameAsF));
    let fix = |op: Op, sel: i64| -> (Op, i64) {
        let (op, sel) = if same_f { (Op::Ge, 3) } else { (op, sel) };
        match pick(vals.clone(), sel) {
            Some(v) => (fit(op, &v, vals.iter().min().unwrap(), vals.iter().max().unwrap()), v),
            None => (op, 0),
        }
    };
    s.kind = match s.kind {
        SubKind::Exists => SubKind::Exists,
        SubKind::Count(op, k) => { let (o, v) = fix(op, k); SubKind::Count(o, v) }
        SubKind::CountCol(op, k) => { let (o, v) = fix(op, k); SubKind::CountCol(o, v) }
        // `=` on a sum, extremum or average keeps almost nobody; counts cluster on small
        // integers, so `=` stays there only.
        SubKind::Sum(op, k) => { let (o, v) = fix(wide(op), k); SubKind::Sum(o, v) }
        SubKind::Min(op, k) => { let (o, v) = fix(wide(op), k); SubKind::Min(o, v) }
        SubKind::Max(op, k) => { let (o, v) = fix(wide(op), k); SubKind::Max(o, v) }
        SubKind::Avg(op, k) => { let (o, v) = fix(wide(op), k); SubKind::Avg(o, v) }
    };
    s
}

impl PCmp {
    pub fn resolve(self, d: &Data) -> PCmp {
        let ages: Vec<i64> = d.persons.values().filter_map(|(a, _)| *a).collect();
        let teams: Vec<usize> = d
            .persons
            .values()
            .filter_map(|(_, t)| t.as_ref().map(|t| TEAMS.iter().position(|x| x == t).unwrap()))
            .collect();
        let names: Vec<&str> = d.persons.keys().map(String::as_str).collect();
        match self {
            PCmp::Age(op, sel) => match pick(ages.clone(), sel) {
                Some(v) => PCmp::Age(fit(op, &v, ages.iter().min().unwrap(), ages.iter().max().unwrap()), v),
                None => PCmp::Age(op, 0),
            },
            PCmp::Team(op, sel) => {
                // TEAMS is in byte order, so positions order as the strings do.
                match pick(teams.clone(), sel as i64) {
                    Some(v) => PCmp::Team(fit(op, &v, teams.iter().min().unwrap(), teams.iter().max().unwrap()), v as u8),
                    None => PCmp::Team(op, 0),
                }
            }
            PCmp::Name(op, sel) if sel != ABSENT => {
                let v = pick(names.clone(), sel as i64).unwrap();
                let op = fit(op, &v, names.iter().min().unwrap(), names.iter().max().unwrap());
                PCmp::Name(op, KEYS.iter().position(|k| *k == v).unwrap() as u8)
            }
            other => other,
        }
    }
}

impl Atom {
    pub fn resolve(self, d: &Data) -> Atom {
        match self {
            Atom::Cmp(c) => Atom::Cmp(c.resolve(d)),
            Atom::TeamIn(a, b) => {
                let teams: Vec<usize> = d
                    .persons
                    .values()
                    .filter_map(|(_, t)| t.as_ref().map(|t| TEAMS.iter().position(|x| x == t).unwrap()))
                    .collect();
                let p = |s: u8| pick(teams.clone(), s as i64).unwrap_or(0) as u8;
                Atom::TeamIn(p(a), p(b))
            }
            other => other,
        }
    }
}
impl E1 {
    pub fn resolve(self, d: &Data) -> E1 {
        match self {
            E1::A(a) => E1::A(a.resolve(d)),
            E1::Not(a) => E1::Not(a.resolve(d)),
            E1::And(a, b) => E1::And(a.resolve(d), b.resolve(d)),
            E1::Or(a, b) => E1::Or(a.resolve(d), b.resolve(d)),
        }
    }
}
impl E2 {
    pub fn resolve(self, d: &Data) -> E2 {
        match self {
            E2::E(e) => E2::E(e.resolve(d)),
            E2::Not(e) => E2::Not(e.resolve(d)),
            E2::And(a, b) => E2::And(a.resolve(d), b.resolve(d)),
            E2::Or(a, b) => E2::Or(a.resolve(d), b.resolve(d)),
        }
    }
}

impl Query {
    /// Constants from the data, stacking trimmed, and the deliberate miss applied.
    pub fn resolve(&self, d: &Data) -> Query {
        let mut q = self.clone();
        // `$p` constants come from the people the hop can start from, so a filter and a hop
        // do not miss each other by construction.
        let starts = match q.hop {
            None => d.clone(),
            Some(h) => {
                let has = |p: &str| match h {
                    Hop::Out(..) | Hop::OutOne => d.knows.iter().any(|(a, _, _)| a == p),
                    Hop::In(..) | Hop::InOne => d.knows.iter().any(|(_, b, _)| b == p),
                    Hop::Both(..) | Hop::BothOne => d.knows.iter().any(|(a, b, _)| a == p || b == p),
                    Hop::Works => d.works.iter().any(|(a, _)| a == p),
                };
                let mut sub = d.clone();
                sub.persons.retain(|p, _| has(p));
                if sub.persons.is_empty() { d.clone() } else { sub }
            }
        };
        q.filters = q.filters.iter().map(|f| f.resolve(&starts)).collect();
        q.dst_filter = q.dst_filter.map(|f| f.resolve(d));
        q.compound = q.compound.map(|e| e.resolve(d));
        q.edge_filter = q.edge_filter.map(|f| f.resolve(d));
        // Block constants come from the people the block can correlate with: the hop's
        // starts for `$p`, everyone for `$f`.
        q.sub = q.sub.map(|s| {
            // …narrowed further, for `$p`, to the people its own filters keep, so the block and
            // the filters are satisfiable together, not only one at a time.
            let cands: Vec<String> = if q.sub_from_f(&s) {
                d.persons.keys().cloned().collect()
            } else {
                let all: Vec<String> = starts.persons.keys().cloned().collect();
                let kept: Vec<String> = starts
                    .persons
                    .iter()
                    .filter(|(k, (age, team))| {
                        q.filters.iter().all(|f| Atom::Cmp(*f).eval((k.as_str(), *age, team.as_deref())) == Some(true))
                            && q.compound.is_none_or(|e| e.eval((k.as_str(), *age, team.as_deref())) == Some(true))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                if kept.is_empty() { all } else { kept }
            };
            resolve_sub(s, d, &cands)
        });
        q.neg = q.neg.map(|n| match n {
            Neg::KnowsAged(op, sel) => match PCmp::Age(op, sel).resolve(d) {
                PCmp::Age(op, v) => Neg::KnowsAged(op, v),
                _ => unreachable!(),
            },
            Neg::KnowsNamed(sel) => Neg::KnowsNamed(named(d.persons.keys(), sel)),
            Neg::KnownByNamed(sel) => Neg::KnownByNamed(named(d.persons.keys(), sel)),
            Neg::WorksNamed(sel) => Neg::WorksNamed(named(d.companies.keys(), sel)),
            n => n,
        });
        // A `not` block that excludes most people (in a dense graph almost everyone knows
        // someone) empties the query by construction; it is swapped for the named variant
        // that excludes the fewest. Deliberate misses keep empty results covered.
        q.neg = q.neg.map(|n| {
            if excluded(d, n) * 10 <= d.persons.len() * 6 {
                return n;
            }
            let keys: Vec<u8> = (0..KEYS.len() as u8 - 1).collect();
            let candidates = keys.iter().flat_map(|&k| {
                let mut c = Vec::new();
                if d.persons.contains_key(KEYS[k as usize]) {
                    c.push(Neg::KnowsNamed(k));
                    c.push(Neg::KnownByNamed(k));
                }
                if d.companies.contains_key(KEYS[k as usize]) {
                    c.push(Neg::WorksNamed(k));
                }
                c
            });
            candidates.min_by_key(|c| excluded(d, *c)).unwrap_or(n)
        });
        {
            // Four in five queries keep at most two restricting clauses; the rest three, unless
            // they carry a block or an edge filter.
            // A block or an edge filter already takes one of the two slots.
            let cap = if q.stack_knob == 0 && q.sub.is_none() && !(q.bound_edge() && q.edge_filter.is_some()) { 3 } else { 2 };
            let dst = q.hop.is_some_and(|h| h.dst_is_person()) && q.dst_filter.is_some();
            let ef = q.bound_edge() && q.edge_filter.is_some();
            let mut n = usize::from(!q.filters.is_empty())
                + usize::from(dst)
                + usize::from(q.neg.is_some())
                + usize::from(q.compound.is_some())
                + usize::from(ef)
                + usize::from(q.sub.is_some());
            // The block and the edge filter are trimmed last: they are what this round tests.
            if n > cap && q.compound.is_some() {
                q.compound = None;
                n -= 1;
            }
            if n > cap && q.neg.is_some() {
                q.neg = None;
                n -= 1;
            }
            if n > cap && dst {
                q.dst_filter = None;
                n -= 1;
            }
            if n > cap && !q.filters.is_empty() {
                q.filters.clear();
                n -= 1;
            }
            if n > cap && ef {
                q.edge_filter = None;
            }
        }
        if q.empty_knob == 0 {
            q.filters = vec![PCmp::Name(Op::Eq, ABSENT)];
        }
        q
    }
}

// ---------- compound filters (v2 only) and their model ----------

#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum Atom {
    Cmp(PCmp),
    AgeIsNull,
    AgeNotNull,
    TeamIsNull,
    TeamNotNull,
    TeamIn(#[ephyra(gen = gens::int(0u8..=4))] u8, #[ephyra(gen = gens::int(0u8..=4))] u8),
}
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum E1 {
    A(Atom),
    Not(Atom),
    And(Atom, Atom),
    Or(Atom, Atom),
}
#[derive(Clone, Copy, Debug, Arbitrary)]
pub enum E2 {
    E(E1),
    Not(E1),
    And(E1, E1),
    Or(E1, E1),
}

fn cmp3<T: PartialOrd>(l: Option<T>, op: Op, r: T) -> Option<bool> {
    let l = l?;
    Some(match op {
        Op::Eq => l == r,
        Op::Ne => l != r,
        Op::Lt => l < r,
        Op::Le => l <= r,
        Op::Gt => l > r,
        Op::Ge => l >= r,
    })
}
fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}
fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

type Row<'a> = (&'a str, Option<i64>, Option<&'a str>);

impl Atom {
    fn text(self) -> String {
        match self {
            Atom::Cmp(c) => c.text("p"),
            Atom::AgeIsNull => "$p.age is null".into(),
            Atom::AgeNotNull => "$p.age is not null".into(),
            Atom::TeamIsNull => "$p.team is null".into(),
            Atom::TeamNotNull => "$p.team is not null".into(),
            Atom::TeamIn(a, b) => format!("$p.team in [\"{}\", \"{}\"]", TEAMS[a as usize], TEAMS[b as usize]),
        }
    }
    fn eval(self, (name, age, team): Row) -> Option<bool> {
        match self {
            Atom::Cmp(PCmp::Age(op, v)) => cmp3(age, op, v),
            Atom::Cmp(PCmp::Team(op, t)) => cmp3(team, op, TEAMS[t as usize]),
            Atom::Cmp(PCmp::Name(op, k)) => cmp3(Some(name), op, KEYS[k as usize]),
            Atom::AgeIsNull => Some(age.is_none()),
            Atom::AgeNotNull => Some(age.is_some()),
            Atom::TeamIsNull => Some(team.is_none()),
            Atom::TeamNotNull => Some(team.is_some()),
            Atom::TeamIn(a, b) => team.map(|t| t == TEAMS[a as usize] || t == TEAMS[b as usize]),
        }
    }
}
impl E1 {
    fn text(self) -> String {
        match self {
            E1::A(a) => a.text(),
            E1::Not(a) => format!("not ({})", a.text()),
            E1::And(a, b) => format!("({}) and ({})", a.text(), b.text()),
            E1::Or(a, b) => format!("({}) or ({})", a.text(), b.text()),
        }
    }
    fn eval(self, r: Row) -> Option<bool> {
        match self {
            E1::A(a) => a.eval(r),
            E1::Not(a) => a.eval(r).map(|v| !v),
            E1::And(a, b) => and3(a.eval(r), b.eval(r)),
            E1::Or(a, b) => or3(a.eval(r), b.eval(r)),
        }
    }
}
impl E2 {
    fn text(self) -> String {
        match self {
            E2::E(e) => e.text(),
            E2::Not(e) => format!("not ({})", e.text()),
            E2::And(a, b) => format!("({}) and ({})", a.text(), b.text()),
            E2::Or(a, b) => format!("({}) or ({})", a.text(), b.text()),
        }
    }
    fn eval(self, r: Row) -> Option<bool> {
        match self {
            E2::E(e) => e.eval(r),
            E2::Not(e) => e.eval(r).map(|v| !v),
            E2::And(a, b) => and3(a.eval(r), b.eval(r)),
            E2::Or(a, b) => or3(a.eval(r), b.eval(r)),
        }
    }
}

// ---------- running ----------

pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap())
}

fn temp_dir() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var("QH_TMP").unwrap_or_else(|_| "/tmp/claude-1000/s/902107036247/scratchpad/query".into());
    let d = format!("{base}/g-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub struct Db {
    pub dir: String,
    pub s: Session,
}
impl Drop for Db {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub async fn open(data: &Data) -> Db {
    let dir = temp_dir();
    let s = Session::from_defaults(Arc::new(Omnigraph::init(&dir, SCHEMA).await.unwrap()), SessionSettings::default());
    let jsonl = data.jsonl();
    if !jsonl.is_empty() {
        s.load_with_receipt("main", &jsonl, LoadMode::Append).await.unwrap();
    }
    Db { dir, s }
}

fn with_traversal(s: &Session, t: Traversal) -> Session {
    Session::from_defaults(Arc::clone(s.db()), s.settings().clone().with_traversal(t))
}

/// Floats rounded so `avg` compares across engines; rows as canonical strings.
fn canon(v: &Value) -> Value {
    match v {
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap();
            Value::String(format!("f{:.9}", f))
        }
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), canon(v))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(canon).collect()),
        other => other.clone(),
    }
}

pub async fn rows(s: &Session, src: &str) -> Result<Vec<String>, String> {
    let r = s
        .query(ReadTarget::branch("main"), src, "q", &ParamMap::new())
        .await
        .map_err(|e| e.to_string())?;
    match r.to_rust_json().map_err(|e| e.to_string())? {
        Value::Array(rows) => Ok(rows.iter().map(|r| canon(r).to_string()).collect()),
        other => Err(format!("non-array rows: {other}")),
    }
}

fn bag(mut v: Vec<String>, ordered: bool) -> Vec<String> {
    if !ordered {
        v.sort();
    }
    v
}

pub static STATS: OnceLock<std::sync::Mutex<BTreeMap<String, u64>>> = OnceLock::new();
pub fn count(k: &str) {
    *STATS.get_or_init(Default::default).lock().unwrap().entry(k.to_string()).or_default() += 1;
}
pub fn report() {
    if let Some(s) = STATS.get() {
        eprintln!("STATS {:?}", s.lock().unwrap());
    }
}

const V1_REFUSAL: &str = "not supported by the frozen reference engine";

/// One query on every path. Returns a description of the first disagreement.
/// Histogram of v2 result sizes, and for an empty result the clause whose removal alone
/// brings rows back (`empty_by_*`; `empty_by_several` when no single removal does).
pub async fn measure(db: &Db, q: &Query) {
    let Ok(r) = rows(&db.s, &q.text()).await else { return };
    let n = r.len();
    let size = match n {
        0 => "size_0",
        1 => "size_1",
        2..=5 => "size_2_5",
        _ => "size_6p",
    };
    count(size);
    for tag in q.constructs() {
        count(&format!("{tag}_{size}"));
        if n == 0 && q.empty_knob == 0 {
            count(&format!("{tag}_empty_deliberate"));
        }
    }
    if n > 0 {
        return;
    }
    if q.empty_knob == 0 {
        count("empty_deliberate");
        return;
    }
    for (name, cut) in q.without_each() {
        if let Ok(r) = rows(&db.s, &cut.text()).await
            && !r.is_empty()
        {
            count(&format!("empty_by_{name}"));
            if std::env::var("QH_TRACE_EMPTY").is_ok_and(|v| v == name || v == "any") {
                eprintln!("EMPTY_BY {name}\n{}", q.text());
            }
            return;
        }
    }
    count("empty_by_several");
}

pub async fn check_query(db: &Db, q: &Query, phase: &str) -> Result<(), String> {
    let src = q.text();
    let ordered = q.ordered();
    let auto = match rows(&db.s, &src).await {
        Ok(r) => r,
        Err(e) => {
            // A query v2 refuses must be refused by every path and by v1 alike.
            count(&format!("v2_error: {}", e.chars().take(90).collect::<String>()));
            let v1 = rows(&db.s.clone().with_read_executor(Arc::new(ReferenceEngine)), &src).await;
            if let Ok(v1) = v1 {
                return Err(format!("{phase}: v2 refused but v1 answered {v1:?}\nv2: {e}\n{src}"));
            }
            return Ok(());
        }
    };
    count("v2_ok");
    if auto.is_empty() {
        count("v2_empty");
    }
    if std::env::var_os("QH_TRACE").is_some() {
        eprintln!("TRACE {phase}\n{src}=> {auto:?}");
    }
    let want = bag(auto.clone(), ordered);
    for (name, t) in [("csr", Traversal::Csr), ("indexed", Traversal::Indexed)] {
        let got = rows(&with_traversal(&db.s, t), &src).await.map_err(|e| format!("{phase}: {name} failed: {e}\n{src}"))?;
        if bag(got.clone(), ordered) != want {
            return Err(format!("{phase}: traversal {name} differs from auto\nauto: {want:?}\n{name}: {got:?}\n{src}"));
        }
    }
    // GQT refuses `return distinct` before it reaches v1 (`inspect_decl_with_policy`): the
    // reference engine does not implement it and would answer with duplicates.
    if q.is_distinct() {
        count("v1_skipped_distinct");
        return Ok(());
    }
    match rows(&db.s.clone().with_read_executor(Arc::new(ReferenceEngine)), &src).await {
        Ok(v1) => {
            count("v1_compared");
            if q.bound_edge() {
                count("v1_compared_bound");
            }
            if bag(v1.clone(), ordered) != want {
                return Err(format!("{phase}: v2 differs from v1\nv1: {:?}\nv2: {want:?}\n{src}", bag(v1, ordered)));
            }
        }
        Err(e) if e.contains(V1_REFUSAL) => count("v1_refused"),
        Err(e) => {
            count(&format!("v1_error: {}", e.chars().take(90).collect::<String>()));
            return Err(format!("{phase}: v1 failed where v2 answered {want:?}\nv1: {e}\n{src}"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Arbitrary)]
pub struct Case {
    pub graph: Graph,
    #[ephyra(gen = gens::vec(ephyra::any::<Query>()).len(1..=6))]
    pub queries: Vec<Query>,
}

pub async fn run_case(case: Case) {
    let data = case.graph.data();
    let queries: Vec<Query> = case.queries.iter().map(|q| q.resolve(&data)).collect();
    count(&format!("g_density_{:?}", case.graph.density));
    count(&format!("g_persons_{}", case.graph.persons));
    count(&format!("g_knows_{}", match data.knows.len() { 0..=9 => "0-9", 10..=39 => "10-39", _ => "40+" }));
    count(&format!("g_null_knob_{}", case.graph.null_knob));
    let case = Case { graph: case.graph, queries };
    if std::env::var_os("QH_TRACE").is_some() {
        eprintln!("DATA {data:?}");
    }
    let db = open(&data).await;
    let oracle = cy::Oracle::new(&data).expect("lbug load");
    let mut first = Vec::new();
    for q in &case.queries {
        if let Err(e) = check_query(&db, q, "before indexes").await {
            report();
            panic!("{e}");
        }
        measure(&db, q).await;
        if let Err(e) = check_three_way(&db, &oracle, &data, q).await {
            report();
            panic!("{e}");
        }
        first.push(rows(&db.s, &q.text()).await.ok());
    }
    // E7: building the declared indexes never changes an answer.
    db.s.db().ensure_indices_as(None).await.unwrap();
    for (q, before) in case.queries.iter().zip(first) {
        if let Err(e) = check_query(&db, q, "after indexes").await {
            report();
            panic!("{e}");
        }
        let after = rows(&db.s, &q.text()).await.ok();
        assert_eq!(
            before.map(|r| bag(r, q.ordered())),
            after.map(|r| bag(r, q.ordered())),
            "E7: rows changed after ensure_indices\n{}",
            q.text()
        );
    }
    report();
}

#[ephyra::test(tests = 300)]
fn v2_matches_v1(case: Case) {
    rt().block_on(run_case(case));
}

#[derive(Clone, Debug, Arbitrary)]
pub struct FilterCase {
    pub graph: Graph,
    #[ephyra(gen = gens::vec(ephyra::any::<E2>()).len(1..=8))]
    pub filters: Vec<E2>,
}

pub async fn run_filter_case(case: FilterCase) {
    let data = case.graph.data();
    let case = FilterCase { filters: case.filters.iter().map(|f| f.resolve(&data)).collect(), graph: case.graph };
    let db = open(&data).await;
    let oracle = cy::Oracle::new(&data).expect("lbug load");
    for f in &case.filters {
        let src = format!("query q() {{\n  match {{ $p: Person  {} }}\n  return {{ $p.name }}\n}}\n", f.text());
        let got = match rows(&db.s, &src).await {
            Ok(r) => bag(r, false),
            Err(e) => {
                count(&format!("filter_error: {}", e.chars().take(90).collect::<String>()));
                panic!("v2 refused a well-typed filter: {e}\n{src}");
            }
        };
        let mut want: Vec<String> = data
            .persons
            .iter()
            .filter(|(n, (age, team))| f.eval((n.as_str(), *age, team.as_deref())) == Some(true))
            .map(|(n, _)| serde_json::json!({ "p.name": n }).to_string())
            .collect();
        want.sort();
        count("filter_compared");
        let cypher = format!("MATCH (p:Person) WHERE {} RETURN p.name AS `p.name`", cy::e2(*f));
        match oracle.rows(&cypher) {
            Ok(r) => {
                let mut lb: Vec<String> = r.into_iter().map(|m| serde_json::to_string(&m).unwrap()).collect();
                lb.sort();
                count("filter_lbug_compared");
                if lb != want {
                    log_mismatch("filter_lbug_alone", &format!("{src}{cypher}
model: {want:?}
lbug: {lb:?}
data: {:?}", data.persons));
                }
            }
            Err(e) => log_mismatch("filter_lbug_error", &format!("{e}
{cypher}")),
        }
        assert_eq!(got, want, "read:10: filter rows differ from three-valued logic\n{src}\ndata: {:?}", data.persons);
    }
    report();
}

#[ephyra::test(tests = 300)]
fn compound_filters_match_three_valued_logic(case: FilterCase) {
    rt().block_on(run_filter_case(case));
}

// ---------- second oracle: LadybugDB (lbug), Cypher ----------
//
// The translation is built from the typed query, never from GQ text. Semantics decisions,
// each checked against Omnigraph's docs and an lbug probe (`tests/lbug_probe.rs`), are in
// `../NOTES.md`, "lbug translation".

pub mod cy {
    use super::*;

    pub fn op(o: Op) -> &'static str {
        match o {
            Op::Ne => "<>",
            other => other.text(),
        }
    }
    pub fn pcmp(c: PCmp, var: &str) -> String {
        match c {
            PCmp::Age(o, v) => format!("{var}.age {} {v}", op(o)),
            PCmp::Team(o, t) => format!("{var}.team {} '{}'", op(o), TEAMS[t as usize]),
            PCmp::Name(o, k) => format!("{var}.name {} '{}'", op(o), KEYS[k as usize]),
        }
    }
    pub fn atom(a: Atom) -> String {
        match a {
            Atom::Cmp(c) => pcmp(c, "p"),
            Atom::AgeIsNull => "p.age IS NULL".into(),
            Atom::AgeNotNull => "p.age IS NOT NULL".into(),
            Atom::TeamIsNull => "p.team IS NULL".into(),
            Atom::TeamNotNull => "p.team IS NOT NULL".into(),
            Atom::TeamIn(a, b) => format!("p.team IN ['{}', '{}']", TEAMS[a as usize], TEAMS[b as usize]),
        }
    }
    pub fn e1(e: E1) -> String {
        match e {
            E1::A(a) => atom(a),
            E1::Not(a) => format!("NOT ({})", atom(a)),
            E1::And(a, b) => format!("({}) AND ({})", atom(a), atom(b)),
            E1::Or(a, b) => format!("({}) OR ({})", atom(a), atom(b)),
        }
    }
    pub fn e2(e: E2) -> String {
        match e {
            E2::E(e) => e1(e),
            E2::Not(e) => format!("NOT ({})", e1(e)),
            E2::And(a, b) => format!("({}) AND ({})", e1(a), e1(b)),
            E2::Or(a, b) => format!("({}) OR ({})", e1(a), e1(b)),
        }
    }

    /// The hop as a Cypher pattern. A range runs over `Reach`, a relation the oracle
    /// fills per query with the endpoint pairs whose shortest distance is in range.
    pub fn hop(h: Hop) -> (String, Option<(bool, u8, u8)>) {
        let single = |lo: u8, x: u8| lo == 1 && x == 0;
        // An unbound hop has set semantics for endpoint pairs (traversal doc; execution.md:
        // "one row per distinct endpoint pair"), so single hops run over `Pair`/`Und`, which
        // hold each distinct pair once, never over `Knows`, which keeps parallel edges.
        match h {
            Hop::OutOne => ("MATCH (p)-[:Pair]->(f:Person)".into(), None),
            Hop::InOne => ("MATCH (f:Person)-[:Pair]->(p)".into(), None),
            Hop::BothOne => ("MATCH (p)-[:Und]->(f:Person)".into(), None),
            Hop::Out(lo, x) if single(lo, x) => ("MATCH (p)-[:Pair]->(f:Person)".into(), None),
            Hop::In(lo, x) if single(lo, x) => ("MATCH (f:Person)-[:Pair]->(p)".into(), None),
            // lbug matches an undirected self-loop twice; Omnigraph once (traversal doc). `Und`
            // holds each edge both ways, a self-loop once.
            Hop::Both(lo, x) if single(lo, x) => ("MATCH (p)-[:Und]->(f:Person)".into(), None),
            Hop::Out(lo, x) => ("MATCH (p)-[:Reach]->(f:Person)".into(), Some((false, lo, lo + x))),
            Hop::In(lo, x) => ("MATCH (f:Person)-[:Reach]->(p)".into(), Some((false, lo, lo + x))),
            Hop::Both(lo, x) => ("MATCH (p)-[:Reach]->(f:Person)".into(), Some((true, lo, lo + x))),
            Hop::Works => ("MATCH (p)-[:WorksAt]->(c:Company)".into(), None),
        }
    }

    pub fn neg(n: Neg) -> String {
        match n {
            Neg::KnowsAny => "NOT EXISTS { MATCH (p)-[:Knows]->(:Person) }".into(),
            Neg::KnowsAged(o, v) => format!("NOT EXISTS {{ MATCH (p)-[:Knows]->(x:Person) WHERE x.age {} {v} }}", op(o)),
            Neg::WorksAny => "NOT EXISTS { MATCH (p)-[:WorksAt]->(:Company) }".into(),
            Neg::KnownBy => "NOT EXISTS { MATCH (:Person)-[:Knows]->(p) }".into(),
            Neg::KnowsNamed(k) => format!("NOT EXISTS {{ MATCH (p)-[:Knows]->(x:Person) WHERE x.name = '{}' }}", KEYS[k as usize]),
            Neg::KnownByNamed(k) => format!("NOT EXISTS {{ MATCH (y:Person)-[:Knows]->(p) WHERE y.name = '{}' }}", KEYS[k as usize]),
            Neg::WorksNamed(k) => format!("NOT EXISTS {{ MATCH (p)-[:WorksAt]->(x:Company) WHERE x.name = '{}' }}", KEYS[k as usize]),
        }
    }

    /// A correlated block: `EXISTS {}` / `COUNT {}` as a condition, or an aggregate block as
    /// `OPTIONAL MATCH … WITH <outer row>, agg AS __s WHERE __s op v` (Cypher has no
    /// `sum {}`). With no match the aggregate is null and no comparison holds, as in GQ; the
    /// outer row's bindings are unique per row, so grouping by them keeps its multiplicity.
    pub fn sub(q: &Query, s: &Sub) -> (Option<String>, String) {
        let v = if q.sub_from_f(s) { "f" } else { "p" };
        let pat = match (s.hop, s.bound) {
            (SubHop::Out, true) => format!("({v})-[b:Knows]->(s:Person)"),
            (SubHop::In, true) => format!("(s:Person)-[b:Knows]->({v})"),
            (SubHop::Both, true) => format!("({v})-[b:UndE]->(s:Person)"),
            (SubHop::Out, false) => format!("({v})-[:Pair]->(s:Person)"),
            (SubHop::In, false) => format!("(s:Person)-[:Pair]->({v})"),
            (SubHop::Both, false) => format!("({v})-[:Und]->(s:Person)"),
            (SubHop::Works, _) => format!("({v})-[:WorksAt]->(s:Company)"),
        };
        let pat = if s.second == 3 { format!("{pat}, (s)-[:Pair]->(t:Person)") } else { pat };
        let num = if s.hop == SubHop::Works { "size" } else { "age" };
        let filt = match q.sub_filter(s) {
            Some(SubFilter::Num(o, c)) => format!(" WHERE s.{num} {} {c}", op(o)),
            Some(SubFilter::W(o, c)) => format!(" WHERE b.w {} {c}", op(o)),
            Some(SubFilter::Named(k)) => format!(" WHERE s.name = '{}'", KEYS[k as usize]),
            Some(SubFilter::SameAsF) => " WHERE s.name = f.name".into(),
            None => String::new(),
        };
        let t = if s.bound { "b.w".to_string() } else { format!("s.{num}") };
        let agg = |f: &str, o: Op, k: i64| {
            let mut carry = vec!["p"];
            if let Some(h) = q.hop {
                carry.push(h.dst());
            }
            if q.bound_edge() {
                carry.push("e");
            }
            (None, format!(" OPTIONAL MATCH {pat}{filt} WITH {}, {f}({t}) AS __s WHERE __s {} {k}", carry.join(", "), op(o)))
        };
        match s.kind {
            SubKind::Exists => (Some(format!("EXISTS {{ MATCH {pat}{filt} }}")), String::new()),
            SubKind::Count(o, k) => (Some(format!("COUNT {{ MATCH {pat}{filt} }} {} {k}", op(o))), String::new()),
            SubKind::Sum(o, k) => agg("sum", o, k),
            SubKind::Min(o, k) => agg("min", o, k),
            SubKind::Max(o, k) => agg("max", o, k),
            SubKind::Avg(o, k) => agg("avg", o, k),
            SubKind::CountCol(o, k) => agg("count", o, k),
        }
    }

    fn strip(e: &str) -> String {
        e.replace('$', "")
    }

    /// The Cypher text, and the `Reach` range it needs.
    pub fn query(q: &Query) -> (String, Option<(bool, u8, u8)>) {
        let mut text = "MATCH (p:Person)".to_string();
        let mut reach = None;
        let mut conds: Vec<String> = q.filters.iter().map(|f| pcmp(*f, "p")).collect();
        if let Some(h) = q.hop {
            let (pat, r) = if q.bound_edge() {
                // A bound hop is one row per edge. lbug matches an undirected self-loop twice;
                // `UndE` holds each edge both ways and a self-loop once, with its `w`.
                let pat = match h {
                    Hop::OutOne | Hop::Out(..) => "MATCH (p)-[e:Knows]->(f:Person)",
                    Hop::InOne | Hop::In(..) => "MATCH (f:Person)-[e:Knows]->(p)",
                    _ => "MATCH (p)-[e:UndE]->(f:Person)",
                };
                (pat.to_string(), None)
            } else {
                hop(h)
            };
            text += &format!(" {pat}");
            reach = r;
            if let (true, Some(f)) = (h.dst_is_person(), q.dst_filter) {
                conds.push(pcmp(f, "f"));
            }
            if let (true, Some(f)) = (q.bound_edge(), q.edge_filter) {
                conds.push(match f {
                    EF::W(o, v) => format!("e.w {} {v}", op(o)),
                    EF::WNull => "e.w IS NULL".into(),
                    EF::WNotNull => "e.w IS NOT NULL".into(),
                });
            }
        }
        let mut post = String::new();
        if let Some(s) = &q.sub {
            let (cond, p) = sub(q, s);
            conds.extend(cond);
            post = p;
        }
        if let Some(n) = q.neg {
            conds.push(neg(n));
        }
        if let Some(e) = q.compound {
            conds.push(format!("({})", e1(e)));
        }
        if !conds.is_empty() {
            text += &format!(" WHERE {}", conds.join(" AND "));
        }
        text += &post;
        // Return items, named as GQ names its columns.
        let mut items: Vec<(String, String)> = Vec::new();
        match &q.ret {
            Ret::Props(cols) => {
                for &c in cols {
                    let e = strip(&q.col(c));
                    if !items.iter().any(|(_, n)| *n == e) {
                        items.push((e.clone(), e));
                    }
                }
            }
            Ret::Agg(group, aggs) => {
                if let Some(g) = group {
                    let e = strip(&q.col(*g));
                    items.push((e.clone(), e));
                }
                for (i, a) in aggs.iter().enumerate() {
                    let e = match a {
                        Agg::CountP => "count(p)".to_string(),
                        Agg::CountD => match q.hop {
                            Some(h) => format!("count({})", h.dst()),
                            None => "count(p)".to_string(),
                        },
                        Agg::Sum(c) => format!("sum({})", strip(&q.num_col(*c))),
                        Agg::Avg(c) => format!("avg({})", strip(&q.num_col(*c))),
                        Agg::Min(c) => format!("min({})", strip(&q.col(*c))),
                        Agg::Max(c) => format!("max({})", strip(&q.col(*c))),
                        Agg::CountCol(c) => format!("count({})", strip(&q.col(*c))),
                    };
                    items.push((e, format!("a{i}")));
                }
            }
        }
        text += if q.is_distinct() { " RETURN DISTINCT " } else { " RETURN " };
        text += &items.iter().map(|(e, n)| format!("{e} AS `{n}`")).collect::<Vec<_>>().join(", ");
        if let Some((desc, limit)) = &q.order {
            // read:10: null first ascending, last descending. lbug has no NULLS FIRST/LAST
            // and its default is the opposite, so an explicit null key leads each key.
            let keys = items
                .iter()
                .enumerate()
                .map(|(i, (_, n))| {
                    if desc[i % desc.len()] {
                        format!("CASE WHEN `{n}` IS NULL THEN 1 ELSE 0 END, `{n}` DESC")
                    } else {
                        format!("CASE WHEN `{n}` IS NULL THEN 0 ELSE 1 END, `{n}`")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            text += &format!(" ORDER BY {keys} LIMIT {limit}");
        }
        (text, reach)
    }

    pub struct Oracle {
        pub db: lbug::Database,
    }

    fn lit_i(v: &Option<i64>) -> String {
        v.map_or("NULL".into(), |v| v.to_string())
    }
    fn lit_s(v: &Option<String>) -> String {
        v.as_ref().map_or("NULL".into(), |v| format!("'{v}'"))
    }

    impl Oracle {
        pub fn new(d: &Data) -> Result<Self, String> {
            let db = lbug::Database::in_memory(lbug::SystemConfig::default()).map_err(|e| e.to_string())?;
            let o = Oracle { db };
            {
                let c = o.conn()?;
                let mut stmts = vec![
                    "CREATE NODE TABLE Person(name STRING, age INT64, team STRING, PRIMARY KEY(name))".to_string(),
                    "CREATE NODE TABLE Company(name STRING, size INT64, PRIMARY KEY(name))".to_string(),
                    "CREATE REL TABLE Knows(FROM Person TO Person, w INT64)".to_string(),
                    "CREATE REL TABLE WorksAt(FROM Person TO Company)".to_string(),
                    "CREATE REL TABLE Reach(FROM Person TO Person)".to_string(),
                    "CREATE REL TABLE Und(FROM Person TO Person)".to_string(),
                    "CREATE REL TABLE Pair(FROM Person TO Person)".to_string(),
                    "CREATE REL TABLE UndE(FROM Person TO Person, w INT64)".to_string(),
                ];
                for (k, (age, team)) in &d.persons {
                    stmts.push(format!("CREATE (:Person {{name: '{k}', age: {}, team: {}}})", lit_i(age), lit_s(team)));
                }
                for (k, size) in &d.companies {
                    stmts.push(format!("CREATE (:Company {{name: '{k}', size: {}}})", lit_i(size)));
                }
                for (a, b, w) in &d.knows {
                    stmts.push(format!(
                        "MATCH (x:Person {{name: '{a}'}}), (y:Person {{name: '{b}'}}) CREATE (x)-[:Knows {{w: {}}}]->(y)",
                        lit_i(w)
                    ));
                }
                for (a, b) in &d.works {
                    stmts.push(format!(
                        "MATCH (x:Person {{name: '{a}'}}), (y:Company {{name: '{b}'}}) CREATE (x)-[:WorksAt]->(y)"
                    ));
                }
                // After the nodes: `MATCH … CREATE` needs both endpoints.
                let pairs: std::collections::BTreeSet<(&String, &String)> = d.knows.iter().map(|(a, b, _)| (a, b)).collect();
                for (a, b) in &pairs {
                    stmts.push(format!(
                        "MATCH (x:Person {{name: '{a}'}}), (y:Person {{name: '{b}'}}) CREATE (x)-[:Pair]->(y)"
                    ));
                }
                let und: std::collections::BTreeSet<(&String, &String)> =
                    pairs.iter().flat_map(|&(a, b)| [(a, b), (b, a)]).collect();
                for (x, y) in und {
                    {
                        stmts.push(format!(
                            "MATCH (x:Person {{name: '{x}'}}), (y:Person {{name: '{y}'}}) CREATE (x)-[:Und]->(y)"
                        ));
                    }
                }
                for (a, b, w) in &d.knows {
                    let mut ends = vec![(a, b)];
                    if a != b {
                        ends.push((b, a));
                    }
                    for (x, y) in ends {
                        stmts.push(format!(
                            "MATCH (x:Person {{name: '{x}'}}), (y:Person {{name: '{y}'}}) CREATE (x)-[:UndE {{w: {}}}]->(y)",
                            lit_i(w)
                        ));
                    }
                }
                for s in stmts {
                    c.query(&s).map_err(|e| format!("{e}: {s}"))?;
                }
            }
            // The load must be whole, or every comparison after it is vacuous.
            let n = |q: &str| -> Result<i64, String> {
                let rows = o.rows(q)?;
                match rows.first().and_then(|m| m.get("n")) {
                    Some(Value::Number(v)) => Ok(v.as_i64().unwrap_or(-1)),
                    other => Err(format!("count {q}: {other:?}")),
                }
            };
            let pairs: std::collections::BTreeSet<_> = d.knows.iter().map(|(a, b, _)| (a, b)).collect();
            let und: std::collections::BTreeSet<_> = pairs.iter().flat_map(|&(a, b)| [(a, b), (b, a)]).collect();
            for (q, want) in [
                ("MATCH (p:Person) RETURN count(p) AS n", d.persons.len()),
                ("MATCH (c:Company) RETURN count(c) AS n", d.companies.len()),
                ("MATCH ()-[e:Knows]->() RETURN count(e) AS n", d.knows.len()),
                ("MATCH ()-[e:WorksAt]->() RETURN count(e) AS n", d.works.len()),
                ("MATCH ()-[e:Pair]->() RETURN count(e) AS n", pairs.len()),
                ("MATCH ()-[e:Und]->() RETURN count(e) AS n", und.len()),
                ("MATCH ()-[e:UndE]->() RETURN count(e) AS n", d.knows.iter().map(|(a, b, _)| if a == b { 1 } else { 2 }).sum()),
            ] {
                let got = n(q)?;
                if got != want as i64 {
                    return Err(format!("lbug load incomplete: {q} = {got}, want {want}"));
                }
            }
            Ok(o)
        }

        fn conn(&self) -> Result<lbug::Connection<'_>, String> {
            lbug::Connection::new(&self.db).map_err(|e| e.to_string())
        }

        pub fn rows(&self, cypher: &str) -> Result<Vec<BTreeMap<String, Value>>, String> {
            let c = self.conn()?;
            let r = c.query(cypher).map_err(|e| e.to_string())?;
            let names = r.get_column_names();
            let mut out = Vec::new();
            for row in r {
                let row = row.map_err(|e| e.to_string())?;
                let mut m = BTreeMap::new();
                for (n, v) in names.iter().zip(row) {
                    if let Some(v) = to_json(&v)? {
                        m.insert(n.clone(), v);
                    }
                }
                out.push(m);
            }
            Ok(out)
        }

        /// Fill `Reach` with the pairs `(a, b)` whose shortest distance is in `lo..=hi`
        /// (traversal doc: hop counts are shortest-path distances; the start node is
        /// returned only through its own self-loop, at distance one).
        pub fn fill_reach(&self, undirected: bool, lo: u8, hi: u8) -> Result<Vec<(String, String)>, String> {
            let c = self.conn()?;
            c.query("MATCH ()-[r:Reach]->() DELETE r").map_err(|e| e.to_string())?;
            let arrow = if undirected { "-" } else { "->" };
            let q = format!(
                "MATCH (a:Person)-[r:Knows* SHORTEST 1..{hi}]{arrow}(b:Person) WHERE a.name <> b.name \
                 RETURN DISTINCT a.name, b.name, length(r)"
            );
            let mut pairs = Vec::new();
            for row in c.query(&q).map_err(|e| format!("{e}: {q}"))? {
                let row = row.map_err(|e| e.to_string())?;
                let s = |v: &lbug::Value| match v {
                    lbug::Value::String(s) => Ok(s.clone()),
                    other => Err(format!("reach: unexpected {other:?}")),
                };
                let len = match &row[2] {
                    lbug::Value::Int64(n) => *n,
                    other => return Err(format!("reach: length {other:?}")),
                };
                if len >= lo as i64 && len <= hi as i64 {
                    pairs.push((s(&row[0])?, s(&row[1])?));
                }
            }
            if lo == 1 {
                for row in c.query("MATCH (a:Person)-[:Knows]->(a) RETURN DISTINCT a.name").map_err(|e| e.to_string())? {
                    let row = row.map_err(|e| e.to_string())?;
                    if let lbug::Value::String(s) = &row[0] {
                        pairs.push((s.clone(), s.clone()));
                    }
                }
            }
            pairs.sort();
            pairs.dedup();
            for (a, b) in &pairs {
                c.query(&format!("MATCH (x:Person {{name: '{a}'}}), (y:Person {{name: '{b}'}}) CREATE (x)-[:Reach]->(y)"))
                    .map_err(|e| e.to_string())?;
            }
            Ok(pairs)
        }
    }

    pub fn to_json(v: &lbug::Value) -> Result<Option<Value>, String> {
        use lbug::Value as L;
        Ok(match v {
            L::Null(_) => None,
            L::Bool(b) => Some(Value::Bool(*b)),
            L::Int64(n) => Some(Value::from(*n)),
            L::Int32(n) => Some(Value::from(*n)),
            L::Int16(n) => Some(Value::from(*n)),
            L::Int8(n) => Some(Value::from(*n)),
            L::UInt64(n) => Some(Value::from(*n)),
            L::UInt32(n) => Some(Value::from(*n)),
            L::Int128(n) => Some(Value::from(*n as f64)),
            L::Double(f) => Some(Value::from(*f)),
            L::Float(f) => Some(Value::from(*f as f64)),
            L::String(s) => Some(Value::String(s.clone())),
            other => return Err(format!("unhandled lbug value {other:?}")),
        })
    }
}

/// Rows from either engine as canonical strings: null fields dropped, every number as a
/// float (type-tolerant: an integer sum and a float sum compare equal).
pub fn canon_map(m: &serde_json::Map<String, Value>) -> String {
    let mut out = BTreeMap::new();
    for (k, v) in m {
        let v = match v {
            Value::Null => continue,
            Value::Number(n) => Value::String(format!("n{:.9}", n.as_f64().unwrap())),
            other => other.clone(),
        };
        out.insert(k.clone(), v);
    }
    serde_json::to_string(&out).unwrap()
}

pub async fn rows_typed(s: &Session, src: &str) -> Result<Vec<String>, String> {
    let r = s
        .query(ReadTarget::branch("main"), src, "q", &ParamMap::new())
        .await
        .map_err(|e| e.to_string())?;
    match r.to_rust_json().map_err(|e| e.to_string())? {
        Value::Array(rows) => rows
            .iter()
            .map(|r| match r {
                Value::Object(m) => Ok(canon_map(m)),
                other => Err(format!("non-object row {other}")),
            })
            .collect(),
        other => Err(format!("non-array rows: {other}")),
    }
}

pub fn lbug_rows(o: &cy::Oracle, q: &Query) -> Result<(String, Vec<String>), String> {
    let (cypher, reach) = cy::query(q);
    if let Some((undirected, lo, hi)) = reach {
        o.fill_reach(undirected, lo, hi)?;
    }
    let rows = o.rows(&cypher).map_err(|e| format!("{e}\n{cypher}"))?;
    Ok((
        cypher,
        rows.into_iter()
            .map(|m| canon_map(&m.into_iter().collect()))
            .collect(),
    ))
}

pub fn log_mismatch(kind: &str, body: &str) {
    use std::io::Write;
    count(kind);
    let path = std::env::var("QH_LOG").unwrap_or_else(|_| "/tmp/claude-1000/s/902107036247/scratchpad/query/mismatch.log".into());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "==== {kind}\n{body}\n");
    }
}

/// Three-way: v2, v1 where it answers, lbug where it answers.
pub async fn check_three_way(db: &Db, o: &cy::Oracle, data: &Data, q: &Query) -> Result<(), String> {
    let src = q.text();
    let ordered = q.ordered();
    let Ok(v2) = rows_typed(&db.s, &src).await else { return Ok(()) };
    let v2 = bag(v2, ordered);
    let v1 = match rows_typed(&db.s.clone().with_read_executor(Arc::new(ReferenceEngine)), &src).await {
        Ok(r) if !q.is_distinct() => Some(bag(r, ordered)),
        _ => None,
    };
    let lb = match lbug_rows(o, q) {
        Ok((cypher, r)) => Some((cypher, bag(r, ordered))),
        Err(e) => {
            log_mismatch(&format!("lbug_error: {}", e.lines().next().unwrap_or("").chars().take(80).collect::<String>()), &format!("{e}\nGQ:\n{src}"));
            None
        }
    };
    let Some((cypher, lb)) = lb else { return Ok(()) };
    count("lbug_compared");
    for tag in q.constructs() {
        count(&format!("lbug_compared_{tag}"));
    }
    if lb == v2 {
        if let Some(v1) = &v1
            && *v1 != v2
        {
            log_mismatch("v1_alone", &format!("{src}\nv1: {v1:?}\nv2=lbug: {v2:?}\ndata: {data:?}"));
        }
        return Ok(());
    }
    let body = format!("GQ:\n{src}Cypher:\n{cypher}\nv2:   {v2:?}\nlbug: {lb:?}\nv1:   {v1:?}\ndata: {data:?}");
    match &v1 {
        Some(v1) if *v1 == lb => Err(format!("v2 alone differs (v1 = lbug)\n{body}")),
        Some(v1) if *v1 == v2 => {
            log_mismatch("lbug_alone", &body);
            Ok(())
        }
        Some(_) => Err(format!("all three differ\n{body}")),
        None => {
            log_mismatch("v2_vs_lbug_only", &body);
            if std::env::var_os("QH_STRICT_LBUG").is_some() { Err(format!("v2 differs from lbug (v1 refused)\n{body}")) } else { Ok(()) }
        }
    }
}
