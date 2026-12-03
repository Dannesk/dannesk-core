

use crate::channel::{Amm, OrderBook, CHANNEL};
use crate::utils::trade::BOUND_GUARD_PCT;


pub const DEGENERATE_SPREAD_PCT: f64 = 5.0;


pub fn resolve(base: &str, quote: &str) -> Option<(String, OrderBook, bool)> {
    resolve_by(base, quote, with_amm, false)
}

// each pool drawn by slicer, the exact ticks or the panels rows, and a drawn thin pool turned to the panel's side first so its rows convert exactly
fn resolve_by(base: &str, quote: &str, slicer: fn(&OrderBook) -> OrderBook, drawn: bool) -> Option<(String, OrderBook, bool)> {
    if base == quote {
        return None;
    }
    let want = format!("{base}/{quote}");
    let slice = |pair: String, book: OrderBook| {
        if drawn && pair != want && book.amm.is_some_and(|a| a.base >= DUST_POOL && a.quote >= DUST_POOL && thin(&a)) {
            (want.clone(), slicer(&flip(&book)))
        } else {
            (pair, slicer(&book))
        }
    };
    if base == "XRP" || quote == "XRP" {
        let (pair, book) = CHANNEL.book(base, quote)?;
        let (pair, book) = slice(pair, book);
        return Some((pair, book, false));
    }
    // token pair trades on its own book and pool and through XRP, so its ladder is merged here
    let own = CHANNEL.book(base, quote).map(|(pair, book)| {
        let (pair, book) = slice(pair, book);
        if pair == want { book } else { flip(&book) }
    });
    let bridged = bridge(base, quote, slicer);
    let book = match (own, bridged.as_ref()) {
        (Some(own), Some(bridged)) => merged(&own, bridged),
        (Some(own), None) => own,
        (None, Some(bridged)) => bridged.clone(),
        (None, None) => return None,
    };
    Some((want, book, bridged.is_some()))
}

fn bridge(base: &str, quote: &str, slicer: fn(&OrderBook) -> OrderBook) -> Option<OrderBook> {
    let (_, base_leg) = CHANNEL.book("XRP", base)?;
    let (_, quote_leg) = CHANNEL.book("XRP", quote)?;
    let base_leg = slicer(&base_leg);
    let quote_leg = slicer(&quote_leg);
    Some(OrderBook {
        ledger: base_leg.ledger.min(quote_leg.ledger),
        bids: combine(&quote_leg.bids, &base_leg.asks),
        asks: combine(&quote_leg.asks, &base_leg.bids),
        amm: None,
        require_auth: worse(base_leg.require_auth, quote_leg.require_auth),
        global_freeze: worse(base_leg.global_freeze, quote_leg.global_freeze),
        tick_size: smaller(base_leg.tick_size, quote_leg.tick_size),
    })
}

fn merged(a: &OrderBook, b: &OrderBook) -> OrderBook {
    OrderBook {
        ledger: a.ledger.min(b.ledger),
        bids: merge_side(&a.bids, &b.bids, false),
        asks: merge_side(&a.asks, &b.asks, true),
        amm: None,
        require_auth: worse(a.require_auth, b.require_auth),
        global_freeze: worse(a.global_freeze, b.global_freeze),
        tick_size: smaller(a.tick_size, b.tick_size),
    }
}

fn smaller(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (t, None) | (None, t) => t,
    }
}

fn flip(book: &OrderBook) -> OrderBook {
    let side = |levels: &[(f64, f64)]| {
        levels
            .iter()
            .filter(|&&(p, _)| p > 0.0)
            .map(|&(p, a)| (1.0 / p, a * p))
            .collect::<Vec<_>>()
    };
    OrderBook {
        ledger: book.ledger,
        bids: side(&book.asks),
        asks: side(&book.bids),
        amm: book.amm.map(|a| crate::channel::Amm { base: a.quote, quote: a.base, fee_pct: a.fee_pct }),
        require_auth: book.require_auth,
        global_freeze: book.global_freeze,
        tick_size: book.tick_size,
    }
}

const AMM_SLICES: usize = 40;
const DUST_POOL: f64 = 1.0;
const THIN_TICK: f64 = 0.1;

pub fn with_amm(book: &OrderBook) -> OrderBook {
    with_pool(book, false)
}

// thin pool's ticks are merged into readable rows priced at their outer edge
pub fn with_amm_shown(book: &OrderBook) -> OrderBook {
    with_pool(book, true)
}

fn with_pool(book: &OrderBook, merge: bool) -> OrderBook {
    let Some(pool) = book.amm.filter(|a| a.base >= DUST_POOL && a.quote > 0.0 && a.fee_pct >= 0.0 && a.fee_pct < 100.0) else {
        return book.clone();
    };
    let (bid_slices, ask_slices) = if merge && thin(&pool) { base_rows(&pool) } else { tick_rows(&pool) };
    OrderBook {
        ledger: book.ledger,
        bids: merge_side(&book.bids, &bid_slices, false),
        asks: merge_side(&book.asks, &ask_slices, true),
        amm: book.amm,
        require_auth: book.require_auth,
        global_freeze: book.global_freeze,
        tick_size: book.tick_size,
    }
}

// a tick at the pool's touch holds under THIN_TICK of the base, too little to read as a row
fn thin(pool: &Amm) -> bool {
    let (x, y, g) = (pool.base, pool.quote, 1.0 - pool.fee_pct / 100.0);
    let tick = display_tick(y / x);
    let depth_bid = |p: f64| ((x * y * g / p).sqrt() - x) / g;
    let near = (y / x * g / tick - 1e-9).floor() * tick;
    near > tick && depth_bid(near - tick) - depth_bid(near) < THIN_TICK
}

// The pool one display tick per row, the ladder the quote reads
fn tick_rows(pool: &Amm) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
    let f = pool.fee_pct / 100.0;
    let (x, y) = (pool.base, pool.quote);
    let spot = y / x;
    let tick = display_tick(spot);

    let q_bid = spot * (1.0 - f);
    let depth_bid = |p: f64| ((x * y * (1.0 - f) / p).sqrt() - x) / (1.0 - f);
    let mut bid_slices: Vec<(f64, f64)> = Vec::with_capacity(AMM_SLICES);
    let mut prev = 0.0;
    let mut edge = (q_bid / tick - 1e-9).floor() * tick;
    for _ in 0..AMM_SLICES {
        if edge <= 0.0 { break; }
        let d = depth_bid(edge);
        if d - prev > 0.0 {
            bid_slices.push((edge, d - prev));
        }
        prev = d;
        edge -= tick;
    }

    let q_ask = spot / (1.0 - f);
    let depth_ask = |p: f64| x * (1.0 - (y / (x * p * (1.0 - f))).sqrt());
    let mut ask_slices: Vec<(f64, f64)> = Vec::with_capacity(AMM_SLICES);
    let mut prev = 0.0;
    let mut edge = (q_ask / tick + 1e-9).ceil() * tick;
    for _ in 0..AMM_SLICES {
        let d = depth_ask(edge);
        if d - prev > 0.0 {
            ask_slices.push((edge, d - prev));
        }
        prev = d;
        edge += tick;
    }
    (bid_slices, ask_slices)
}

fn base_rows(pool: &Amm) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
    let (x, y, g) = (pool.base, pool.quote, 1.0 - pool.fee_pct / 100.0);
    let s = (x / AMM_SLICES as f64).min(1.0);
    let bids = (1..=AMM_SLICES).map(|n| (x * y * g / (x + n as f64 * s * g).powi(2), s)).collect();
    let asks = (1..=AMM_SLICES)
        .map(|n| n as f64 * s)
        .take_while(|d| *d < x - s / 2.0)
        .map(|d| (y / (x * g * (1.0 - d / x).powi(2)), s))
        .collect();
    (bids, asks)
}

fn worse(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    }
}

fn merge_side(a: &[(f64, f64)], b: &[(f64, f64)], asks: bool) -> Vec<(f64, f64)> {
    let better = |p: f64, q: f64| if asks { p < q } else { p > q };
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let next = match (a.get(i), b.get(j)) {
            (Some(&l), Some(&r)) => {
                if better(l.0, r.0) || l.0 == r.0 { i += 1; l } else { j += 1; r }
            }
            (Some(&l), None) => { i += 1; l }
            (None, Some(&r)) => { j += 1; r }
            (None, None) => break,
        };
        match out.last_mut() {
            Some(last) if last.0 == next.0 => last.1 += next.1,
            _ => out.push(next),
        }
    }
    out
}

pub fn display_tick(p: f64) -> f64 {
    if p >= 100.0 { 0.01 } else if p >= 1.0 { 0.0001 } else { 0.00001 }
}


pub fn display_levels(levels: &[(f64, f64)], asks: bool, max: usize) -> Vec<(f64, f64, f64)> {
    let mut out: Vec<(f64, f64, f64)> = Vec::with_capacity(max);
    let mut cumulative = 0.0;
    for &(p, a) in levels {
        if p <= 0.0 || a <= 0.0 {
            continue;
        }
        // Dividing whole ticks by an exact power of ten lands each bucket on the decimal it prints
        let per = (1.0 / display_tick(p)).round();
        let bucket = if asks { (p * per - 1e-9).ceil() / per } else { (p * per + 1e-9).floor() / per };
        cumulative += a;
        match out.last_mut() {
            Some(last) if last.0 == bucket => {
                last.1 += a;
                last.2 = cumulative;
            }
            _ => {
                if out.len() == max {
                    break;
                }
                out.push((bucket, a, cumulative));
            }
        }
    }
    out
}


pub fn oriented(base: &str, quote: &str) -> Option<(OrderBook, bool)> {
    let (pair, book, via) = resolve(base, quote)?;
    if pair == format!("{base}/{quote}") {
        return Some((book, via));
    }
    Some((flip(&book), via))
}

// The ladder the book and depth panels draw in a thin pool
pub fn shown(base: &str, quote: &str) -> Option<(OrderBook, bool)> {
    let (pair, book, via) = resolve_by(base, quote, with_amm_shown, true)?;
    if pair == format!("{base}/{quote}") {
        return Some((book, via));
    }
    Some((flip(&book), via))
}

pub fn fmt_price(p: f64) -> String {
    if p >= 100.0 { format!("{p:.2}") } else if p >= 1.0 { format!("{p:.4}") } else { format!("{p:.5}") }
}


pub fn touch(book: &OrderBook) -> Option<f64> {
    book.bids.first().map(|l| l.0).filter(|&p| p > 0.0)
}

pub fn mid_and_spread(book: &OrderBook) -> Option<(f64, f64)> {
    let s = spread_pct(book)?;
    Some(((book.bids[0].0 + book.asks[0].0) / 2.0, s))
}


pub fn spread_pct(book: &OrderBook) -> Option<f64> {
    let bb = book.bids.first().map(|l| l.0).filter(|&p| p > 0.0)?;
    let ba = book.asks.first().map(|l| l.0).filter(|&p| p > 0.0)?;
    Some((ba - bb) / ((bb + ba) / 2.0) * 100.0)
}


#[derive(Debug, Clone, Copy)]
pub struct Quote {
  
    pub vwap: f64,
 
    pub floor: f64,
    pub filled: f64,
    pub receive: f64,

    pub depth_short: bool,

    pub ledger: u64,
  
    pub from_pool: f64,
    pub clob_levels: usize,
    // pay routed through XRP on a token pair
    pub bridged: f64,
    // the worst rate the walk may take, which the signed bound never passes
    pub reach: f64,
}

fn reach(anchor_is_pay: bool) -> f64 {
    if anchor_is_pay { 1.0 - BOUND_GUARD_PCT / 100.0 } else { 1.0 / (1.0 + BOUND_GUARD_PCT / 100.0) }
}

pub fn walk(pay: &str, recv: &str, amount: f64, anchor_is_pay: bool) -> Option<Quote> {
    walk_within(pay, recv, amount, anchor_is_pay, reach(anchor_is_pay))
}

fn walk_within(pay: &str, recv: &str, amount: f64, anchor_is_pay: bool, reach: f64) -> Option<Quote> {
    if amount <= 0.0 || !amount.is_finite() {
        return None;
    }
    if pay != "XRP" && recv != "XRP" && pay != recv {
        return cross_walk(pay, recv, amount, anchor_is_pay, reach);
    }
    let (token, pay_is_xrp) = match (pay, recv) {
        ("XRP", t) if t != "XRP" => (t, true),
        (t, "XRP") if t != "XRP" => (t, false),
        _ => return None,
    };
  
    let (_, book) = CHANNEL.book("XRP", token)?;

  
    let levels: Vec<(f64, f64)> = if pay_is_xrp {
        book.bids.iter().filter(|&&(p, a)| p > 0.0 && a > 0.0).map(|&(p, a)| (p, a)).collect()
    } else {
        book.asks.iter().filter(|&&(p, a)| p > 0.0 && a > 0.0).map(|&(p, a)| (1.0 / p, a * p)).collect()
    };

 
    let pool = book.amm.filter(|p| p.base > 0.0 && p.quote > 0.0 && p.fee_pct >= 0.0 && p.fee_pct < 100.0);
    let (a0, b0, g) = match pool {
        Some(p) => {
            let g = 1.0 - p.fee_pct / 100.0;
            if pay_is_xrp { (p.base, p.quote, g) } else { (p.quote, p.base, g) }
        }
        None => (0.0, 0.0, 1.0),
    };
    let has_pool = pool.is_some() && g > 0.0;
 
    let out_for = |d: f64| b0 * d * g / (a0 + d * g);
    let depth_to = |p: f64| ((a0 * b0 * g / p).sqrt() - a0) / g;
    let best = levels.first().map_or(0.0, |l| l.0).max(if pool.is_some_and(|p| p.base >= DUST_POOL) { b0 / a0 * g } else { 0.0 });
    if best <= 0.0 {
        return None;
    }
    let stop = reach * best;

    let mut spent = 0.0;
    let mut got = 0.0;
    let mut from_pool = 0.0;
    let mut worst = f64::INFINITY;
    let mut ci = 0usize;
    let mut clob_levels = 0usize;
    let mut last_touched: Option<usize> = None;

    for _ in 0..4096 {
        let left = if anchor_is_pay { amount - spent } else { amount - got };
        if left <= 1e-12 {
            break;
        }
        let pool_rate = if has_pool {
            let an = a0 + from_pool;
            let bn = b0 - out_for(from_pool);
            if an > 0.0 && bn > 0.0 { bn / an * g } else { 0.0 }
        } else {
            0.0
        };
        let clob_rate = levels.get(ci).map(|l| l.0).unwrap_or(0.0);
        if pool_rate <= 0.0 && clob_rate <= 0.0 {
            break; 
        }

        if pool_rate > clob_rate {
         
            let room = if clob_rate.max(stop) > 0.0 {
                (depth_to(clob_rate.max(stop)) - from_pool).max(0.0)
            } else {
                f64::INFINITY
            };
            let want = if anchor_is_pay {
                left
            } else {
            
                let bn = b0 - out_for(from_pool);
                if left >= bn { f64::INFINITY } else { (a0 + from_pool) * left / (g * (bn - left)) }
            };
            let take = want.min(room);
            if !(take > 0.0) {
            
                if clob_rate > 0.0 { ci += 1; continue; }
                break;
            }
            if !take.is_finite() {
                break;
            }
            let out = out_for(from_pool + take) - out_for(from_pool);
            if out <= 0.0 {
                break;
            }
            from_pool += take;
            spent += take;
            got += out;
            let an = a0 + from_pool;
            let bn = b0 - out_for(from_pool);
            if an > 0.0 && bn > 0.0 {
                worst = worst.min(bn / an * g);
            }
        } else {
            let (rate, cap) = levels[ci];
            if rate < stop {
                break;
            }
            let want = if anchor_is_pay { left } else { left / rate };
            let take = want.min(cap);
            if take <= 0.0 {
                ci += 1;
                continue;
            }
            spent += take;
            got += take * rate;
            worst = worst.min(rate);
            if last_touched != Some(ci) {
                last_touched = Some(ci);
                clob_levels += 1;
            }
            if take >= cap - 1e-12 {
                ci += 1;
            }
        }
    }

    if spent <= 0.0 || got <= 0.0 || !worst.is_finite() {
        return None;
    }
    let vwap = got / spent;
  
    let floor = floor_sig(worst.min(vwap), 9);
    let target = if anchor_is_pay { spent } else { got };
    Some(Quote {
        vwap,
        floor,
        filled: spent,
        receive: got,
        depth_short: target < amount - amount.abs().max(1.0) * 1e-9,
        ledger: book.ledger,
        from_pool,
        clob_levels,
        bridged: 0.0,
        reach: stop,
    })
}

// steps per token pair walk, fine enough that choosing a source per step costs no measurable price
const CROSS_STEPS: f64 = 512.0;
// the least one may go under the other's price, so two pools priced alike take turns here
const TIE_SLACK: f64 = 1e-4;
const FALL_SLACK: f64 = 0.01;

#[derive(Clone)]
struct Side {
    levels: Vec<(f64, f64)>,
    ci: usize,
    level_used: f64,
    a0: f64,
    b0: f64,
    g: f64,
    has_pool: bool,
    from_pool: f64,
    worst: f64,
    levels_touched: usize,
    last_touched: Option<usize>,
    ledger: u64,
    top: f64,
}

impl Side {
    // pool's reserves sit on the pay and receive sides
    fn of(book: &OrderBook, pay_is_base: bool) -> Self {
        let levels: Vec<(f64, f64)> = if pay_is_base {
            book.bids.iter().filter(|&&(p, a)| p > 0.0 && a > 0.0).copied().collect()
        } else {
            book.asks.iter().filter(|&&(p, a)| p > 0.0 && a > 0.0).map(|&(p, a)| (1.0 / p, a * p)).collect()
        };
        let pool = book.amm.filter(|p| p.base > 0.0 && p.quote > 0.0 && p.fee_pct >= 0.0 && p.fee_pct < 100.0);
        let (a0, b0, g) = match pool {
            Some(p) => {
                let g = 1.0 - p.fee_pct / 100.0;
                if pay_is_base { (p.base, p.quote, g) } else { (p.quote, p.base, g) }
            }
            None => (0.0, 0.0, 1.0),
        };
        // the best rate among the offers. 
        let top = levels.first().map_or(0.0, |l| l.0).max(if pool.is_some_and(|p| p.base >= DUST_POOL) { b0 / a0 * g } else { 0.0 });
        Side {
            levels,
            ci: 0,
            level_used: 0.0,
            a0,
            b0,
            g,
            has_pool: pool.is_some() && g > 0.0,
            from_pool: 0.0,
            worst: f64::INFINITY,
            levels_touched: 0,
            last_touched: None,
            ledger: book.ledger,
            top,
        }
    }

    fn out_for(&self, d: f64) -> f64 {
        self.b0 * d * self.g / (self.a0 + d * self.g)
    }

    // The slope where the pool stands
    fn pool_rate(&self) -> f64 {
        if !self.has_pool {
            return 0.0;
        }
        let d = self.a0 + self.from_pool * self.g;
        if d > 0.0 && self.out_for(self.from_pool) < self.b0 { self.b0 * self.a0 * self.g / (d * d) } else { 0.0 }
    }

    fn clob_rate(&self) -> f64 {
        self.levels.get(self.ci).map(|l| l.0).unwrap_or(0.0)
    }

    // The best receive for offer, zero once the side is dry
    fn rate(&self) -> f64 {
        self.pool_rate().max(self.clob_rate())
    }

    fn take(&mut self, want: f64, by_pay: bool, stop: f64) -> (f64, f64) {
        let (mut spent, mut got) = (0.0, 0.0);
        for _ in 0..4096 {
            let left = if by_pay { want - spent } else { want - got };
            if left <= want.abs().max(1.0) * 1e-12 {
                break;
            }
            let (pool, clob) = (self.pool_rate(), self.clob_rate());
            let best = pool.max(clob);
            if best <= 0.0 || best < stop {
                break;
            }
            if pool > clob {
                let target = clob.max(stop);
                let room = if target > 0.0 {
                    (((self.a0 * self.b0 * self.g / target).sqrt() - self.a0) / self.g - self.from_pool).max(0.0)
                } else {
                    f64::INFINITY
                };
                let need = if by_pay {
                    left
                } else {
                    let bn = self.b0 - self.out_for(self.from_pool);
                    if left >= bn { f64::INFINITY } else { (self.a0 + self.from_pool * self.g) * left / (self.g * (bn - left)) }
                };
                let take = need.min(room);
                let out = if take > 0.0 && take.is_finite() { self.out_for(self.from_pool + take) - self.out_for(self.from_pool) } else { 0.0 };
                // A pool too close to the next level to give anything should step aside..
                if out > 0.0 {
                    self.from_pool += take;
                    spent += take;
                    got += out;
                    self.worst = self.worst.min(self.pool_rate());
                    continue;
                }
                if clob <= 0.0 || clob < stop {
                    break;
                }
            }
            let (rate, cap) = self.levels[self.ci];
            let need = if by_pay { left } else { left / rate };
            let take = need.min(cap - self.level_used);
            if take > 0.0 {
                spent += take;
                got += take * rate;
                self.worst = self.worst.min(rate);
                if self.last_touched != Some(self.ci) {
                    self.last_touched = Some(self.ci);
                    self.levels_touched += 1;
                }
                self.level_used += take;
            }
            if take <= 0.0 || self.level_used >= cap - cap.abs().max(1.0) * 1e-12 {
                self.ci += 1;
                self.level_used = 0.0;
            }
        }
        (spent, got)
    }

    fn used(&self) -> bool {
        self.levels_touched > 0 || self.from_pool > 0.0
    }
}

fn bridge_step(into: &mut Side, out: &mut Side, want: f64, by_pay: bool, stop: f64) -> (f64, f64) {
    let split = |lead: f64, other: f64| lead * (stop / (lead * other)).min(1.0).sqrt();
    if by_pay {
        let first = out.rate();
        if first <= 0.0 {
            return (0.0, 0.0);
        }
        let before = into.clone();
        let (paid, xrp) = into.take(want, true, split(into.rate(), first));
        if xrp <= 0.0 {
            return (0.0, 0.0);
        }
        let (xrp_in, received) = out.take(xrp, true, (if stop > 0.0 { stop / into.worst } else { 0.0 }).min(out.rate()));
        if xrp_in >= xrp - xrp.abs().max(1.0) * 1e-12 {
            return (paid, received);
        }
        *into = before;
        let (paid, _) = into.take(xrp_in, false, 0.0);
        (paid, received)
    } else {
        let first = into.rate();
        if first <= 0.0 {
            return (0.0, 0.0);
        }
        let before = out.clone();
        let (xrp, received) = out.take(want, false, split(out.rate(), first));
        if xrp <= 0.0 {
            return (0.0, 0.0);
        }
        let (paid, xrp_out) = into.take(xrp, false, (if stop > 0.0 { stop / out.worst } else { 0.0 }).min(into.rate()));
        if xrp_out >= xrp - xrp.abs().max(1.0) * 1e-12 {
            return (paid, received);
        }
        *out = before;
        let (_, received) = out.take(xrp_out, true, 0.0);
        (paid, received)
    }
}

/// token pair walked across its own book and pool and the bridge through XRP, each step from whichever pays more.
fn cross_walk(pay: &str, recv: &str, amount: f64, anchor_is_pay: bool, reach: f64) -> Option<Quote> {
    let mut own = CHANNEL.book(pay, recv).map(|(pair, book)| Side::of(&book, pair == format!("{pay}/{recv}")));
    let mut bridge = match (CHANNEL.book("XRP", pay), CHANNEL.book("XRP", recv)) {
        (Some((_, a)), Some((_, b))) => Some((Side::of(&a, false), Side::of(&b, true))),
        _ => None,
    };
    let ledger = own
        .iter()
        .map(|s| s.ledger)
        .chain(bridge.iter().flat_map(|(a, b)| [a.ledger, b.ledger]))
        .min()?;
    let first = own.as_ref().map_or(0.0, |s| s.top).max(bridge.as_ref().map_or(0.0, |(a, b)| a.top * b.top));
    if first <= 0.0 {
        return None;
    }
    let stop = reach * first;
    let step = amount / CROSS_STEPS;
    let (mut spent, mut got, mut bridged) = (0.0, 0.0, 0.0);
    let (mut own_dry, mut bridge_dry) = (false, false);
    let mut top: f64 = 0.0;
    for _ in 0..4096 {
        let left = if anchor_is_pay { amount - spent } else { amount - got };
        if left <= amount.abs().max(1.0) * 1e-12 {
            break;
        }
        let own_rate = own.as_ref().filter(|_| !own_dry).map_or(0.0, Side::rate);
        let bridge_rate = bridge.as_ref().filter(|_| !bridge_dry).map_or(0.0, |(a, b)| a.rate() * b.rate());
        let best = own_rate.max(bridge_rate);
        if best <= 0.0 || best < stop {
            break;
        }
        // source takes what beats the other's price given slack....a basis point until the walk has fallen a hundredth
        top = top.max(best);
        let slack = 1.0 - TIE_SLACK.max((1.0 - best / top) * FALL_SLACK);
        let want = left.min(step);
        if own_rate >= bridge_rate {
            let Some(side) = own.as_mut() else { break };
            let (paid, received) = side.take(want, anchor_is_pay, (bridge_rate * slack).max(stop));
            if paid <= 0.0 || received <= 0.0 {
                own_dry = true;
                continue;
            }
            spent += paid;
            got += received;
        } else {
            let Some((into, out)) = bridge.as_mut() else { break };
            let (paid, received) = bridge_step(into, out, want, anchor_is_pay, (own_rate * slack).max(stop));
            if paid <= 0.0 || received <= 0.0 {
                bridge_dry = true;
                continue;
            }
            spent += paid;
            got += received;
            bridged += paid;
        }
    }

    // The floor is the worst price any source was taken at... the bridge's as the product of its legs worst
    let own_worst = own.as_ref().filter(|s| s.used()).map_or(f64::INFINITY, |s| s.worst);
    let bridge_worst = bridge.as_ref().filter(|_| bridged > 0.0).map_or(f64::INFINITY, |(a, b)| a.worst * b.worst);
    let worst = own_worst.min(bridge_worst);
    if spent <= 0.0 || got <= 0.0 || !worst.is_finite() {
        return None;
    }
    let vwap = got / spent;
    let target = if anchor_is_pay { spent } else { got };
    Some(Quote {
        vwap,
        floor: floor_sig(worst.min(vwap), 9),
        filled: spent,
        receive: got,
        depth_short: target < amount - amount.abs().max(1.0) * 1e-9,
        ledger,
        from_pool: own.as_ref().map_or(0.0, |s| s.from_pool),
        clob_levels: own.as_ref().map_or(0, |s| s.levels_touched),
        bridged,
        reach: stop,
    })
}


fn snap(s: f64) -> f64 {
    let r = s.round();
    if (s - r).abs() <= 4.0 * f64::EPSILON * r.abs().max(1.0) { r } else { s }
}


pub fn floor_to(x: f64, places: usize) -> f64 {
    let k = 10f64.powi(places as i32);
    snap(x * k).floor() / k
}


pub fn floor_sig(x: f64, digits: i32) -> f64 {
    if x <= 0.0 || !x.is_finite() {
        return x;
    }
    let factor = 10f64.powf((digits - 1) as f64 - x.abs().log10().floor());
    (x * factor).floor() / factor
}


pub fn ceil_to(x: f64, places: usize) -> f64 {
    let k = 10f64.powi(places as i32);
    snap(x * k).ceil() / k
}


fn combine(quote_levels: &[(f64, f64)], base_levels: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    let mut q_left = quote_levels.first().map(|l| l.1).unwrap_or(0.0);
    let mut b_left = base_levels.first().map(|l| l.1).unwrap_or(0.0);

    while i < quote_levels.len() && j < base_levels.len() && out.len() < 15 {
        let q_price = quote_levels[i].0;
        let b_price = base_levels[j].0;
        if q_price <= 0.0 || b_price <= 0.0 {
            break;
        }
        let xrp = q_left.min(b_left);
        if xrp > 0.0 {
            out.push((q_price / b_price, xrp * b_price));
        }
        q_left -= xrp;
        b_left -= xrp;
        if q_left <= 0.0 {
            i += 1;
            if i < quote_levels.len() { q_left = quote_levels[i].1; }
        }
        if b_left <= 0.0 {
            j += 1;
            if j < base_levels.len() { b_left = base_levels[j].1; }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::Amm;

    fn pool() -> Amm {
        Amm { base: 1_679_427.563204, quote: 2_314_144.269111297, fee_pct: 0.205 }
    }

    fn book() -> OrderBook {
        OrderBook {
            ledger: 1,
            bids: vec![(1.37502, 305.0), (1.3749, 47.0)],
            asks: vec![(1.37516, 89.0), (1.3757, 471.0)],
            amm: Some(pool()),
            require_auth: Some(false),
            global_freeze: Some(false),
            tick_size: None,
        }
    }

    #[test]
    fn the_constant_product_matches_the_engine() {
        let p = pool();
        let f = p.fee_pct / 100.0;
        let dx = 3033.887481 * (1.0 - f);
        let out = p.quote * dx / (p.base + dx);
        assert!((out - 4164.3948).abs() / 4164.3948 < 1e-4, "{out}");
    }

    #[test]
    fn the_pool_becomes_levels_best_first_that_sum_to_its_depth() {
        let b = with_amm(&book());

        assert!(b.bids[0].0 > 1.37502 && b.bids[0].0 <= 1.37511, "{:?}", b.bids[0]);
        assert!(b.bids.windows(2).all(|w| w[0].0 > w[1].0 && w[1].1 > 0.0));
        assert!(b.asks.windows(2).all(|w| w[0].0 < w[1].0 && w[1].1 > 0.0));
        
        let p = pool();
        let f = p.fee_pct / 100.0;
        let deepest = b.bids.last().unwrap().0;
        let expect = ((p.base * p.quote * (1.0 - f) / deepest).sqrt() - p.base) / (1.0 - f);
        let amm_only: f64 = b.bids.iter().map(|l| l.1).sum::<f64>() - 305.0 - 47.0;
        assert!((amm_only - expect).abs() / expect < 1e-6, "{amm_only} vs {expect}");
        assert!(b.amm.is_some());
    }


    #[test]
    fn an_unanswered_issuer_is_permissive() {
        assert_eq!(worse(None, None), None);
        assert_eq!(worse(Some(false), None), Some(false));
        assert_eq!(worse(None, Some(false)), Some(false));
        // A bridge is only as tradeable as its worst leg.
        assert_eq!(worse(Some(true), Some(false)), Some(true));
        assert_eq!(worse(Some(false), Some(true)), Some(true));
        assert_eq!(worse(Some(true), None), Some(true));
    }

    #[test]
    fn a_book_without_a_pool_is_untouched() {
        let mut b = book();
        b.amm = None;
        let out = with_amm(&b);
        assert_eq!(out.bids, b.bids);
        assert_eq!(out.asks, b.asks);
    }

   
    #[test]
    fn display_buckets_merge_and_accumulate() {
        let bids = vec![(1.42259999, 10.0), (1.42251, 5.0), (1.4224, 1.0)];
        let d = display_levels(&bids, false, 8);
        assert_eq!(d.len(), 2);
        assert!((d[0].0 - 1.4225).abs() < 1e-9 && (d[0].1 - 15.0).abs() < 1e-9 && (d[0].2 - 15.0).abs() < 1e-9);
        assert!((d[1].0 - 1.4224).abs() < 1e-9 && (d[1].2 - 16.0).abs() < 1e-9);
        let asks = vec![(1.42250001, 2.0), (1.4226, 3.0)];
        let d = display_levels(&asks, true, 8);
        assert!((d[0].0 - 1.4226).abs() < 1e-9 && (d[0].1 - 5.0).abs() < 1e-9);
        assert_eq!(display_levels(&asks, true, 1).len(), 1);
    }

  
    #[test]
    fn the_pool_is_consumed_only_down_to_the_next_level() {
        let p = pool();
        let g = 1.0 - p.fee_pct / 100.0;
        let (x, y) = (p.base, p.quote);
        let depth_to = |q: f64| ((x * y * g / q).sqrt() - x) / g;
        let to_book = depth_to(1.37502);
        assert!(to_book > 0.0, "pool touch must beat the book's 1.37502");
        assert!(to_book < x * 0.01, "{to_book} should be a thin top slice");
        assert!(depth_to(1.3749) > to_book);
    }

    #[test]
    fn the_floor_never_sits_above_the_walk() {
        for r in [1.37511_f64, 0.000123456789, 98765.4321, 1.0] {
            assert!(floor_sig(r, 9) <= r, "{r}");
        }
        assert_eq!(floor_sig(1.234567891234, 9), 1.23456789);
        assert!(floor_sig(1.4455000001, 9) <= 1.4455000001);
    }

    #[test]
    fn rounding_goes_the_way_the_bound_points() {
        assert_eq!(floor_to(356.2499, 2), 356.24);
        assert_eq!(ceil_to(703.1854, 2), 703.19);
        assert_eq!(ceil_to(703.19, 2), 703.19);
        assert_eq!(floor_to(250.0, 6), 250.0);
    }

 
    #[test]
    fn a_typed_amount_survives_the_round_trip_to_the_wire() {
        assert_eq!(floor_to(4100.4, 6), 4100.4);
        assert_eq!(floor_to(4260.48, 6), 4260.48);
        assert_eq!(floor_to(1.000001, 6), 1.000001);
        assert_eq!(ceil_to(4260.48, 6), 4260.48);
        assert_eq!(ceil_to(4100.4, 6), 4100.4);
        assert_eq!(floor_to(0.1234567, 6), 0.123456);
        assert_eq!(ceil_to(0.1234561, 6), 0.123457);
    }

    fn levels(ledger: u64, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)>, amm: Option<Amm>) -> OrderBook {
        OrderBook { ledger, bids, asks, amm, require_auth: None, global_freeze: None, tick_size: None }
    }

    fn put(pair: &str, book: OrderBook) {
        CHANNEL.orderbook_tx.send_modify(|books| {
            books.insert(pair.to_string(), book);
        });
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
    }

    // step by step a pool yields to the book a hair sooner than taken whole, so stepped walks agree to a millionth
    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn a_side_walks_one_book_as_the_xrp_pair_walk_does() {
        let book = levels(
            7,
            vec![(1.40, 300.0), (1.39, 900.0)],
            vec![(1.42, 250.0), (1.43, 800.0)],
            Some(Amm { base: 50_000.0, quote: 70_500.0, fee_pct: 0.3 }),
        );
        put("XRP/SIDETEST", book.clone());
        for (pay, recv, pay_is_base) in [("XRP", "SIDETEST", true), ("SIDETEST", "XRP", false)] {
            for by_pay in [true, false] {
                for amount in [10.0, 400.0, 2_500.0] {
                    let q = walk_within(pay, recv, amount, by_pay, 0.0).expect("walks");
                    let mut side = Side::of(&book, pay_is_base);
                    let (paid, got) = side.take(amount, by_pay, 0.0);
                    if by_pay {
                        assert!(
                            close(paid, q.filled) && close(got, q.receive),
                            "{pay}->{recv} {amount}: side {paid}/{got}, walk {}/{}",
                            q.filled,
                            q.receive
                        );
                    } else {
                        // A side prices a later pool chunk by the exact inverse, where the XRP pair walk's estimate overshoots
                        assert!(close(got, amount), "{pay}->{recv} {amount}: side received {got}");
                        assert!(paid <= q.filled * (1.0 + 1e-12), "{pay}->{recv} {amount}: side paid {paid}, walk {}", q.filled);
                        assert!(near(got / paid, q.vwap), "{pay}->{recv} {amount}: side price {}, walk {}", got / paid, q.vwap);
                    }
                    assert!(close(side.worst, q.floor) || side.worst > q.floor, "{} vs {}", side.worst, q.floor);
                }
            }
        }
    }

    #[test]
    fn a_side_in_steps_ends_where_one_take_does() {
        let book = levels(1, vec![(0.95, 400.0), (0.94, 900.0)], vec![], Some(Amm { base: 9_000.0, quote: 8_600.0, fee_pct: 0.2 }));
        let mut whole = Side::of(&book, true);
        let (paid, got) = whole.take(1_000.0, true, 0.0);
        let mut steps = Side::of(&book, true);
        let (mut p, mut g) = (0.0, 0.0);
        for _ in 0..100 {
            let (a, b) = steps.take(10.0, true, 0.0);
            p += a;
            g += b;
        }
        assert!(near(paid, p) && near(got, g), "{paid}/{got} vs {p}/{g}");
    }

    #[test]
    fn a_side_stops_before_anything_priced_under_its_stop() {
        let book = levels(1, vec![(0.95, 400.0), (0.90, 900.0)], vec![], None);
        let mut side = Side::of(&book, true);
        let (paid, got) = side.take(1_000.0, true, 0.93);
        assert!(close(paid, 400.0) && close(got, 380.0), "{paid}/{got}");
        assert!(close(side.rate(), 0.90));
        assert!(close(side.worst, 0.95), "the level under the stop was never touched");
    }

    #[test]
    fn a_token_pair_without_its_own_book_walks_its_two_legs_in_turn() {
        put(
            "XRP/BRIDGEA",
            levels(9, vec![(0.95, 4_000.0), (0.94, 9_000.0)], vec![(0.96, 3_000.0), (0.97, 8_000.0)], Some(Amm { base: 200_000.0, quote: 191_000.0, fee_pct: 0.315 })),
        );
        put(
            "XRP/BRIDGEB",
            levels(8, vec![(0.92, 500.0), (0.90, 2_000.0)], vec![(0.94, 400.0), (0.95, 1_500.0)], Some(Amm { base: 354.0, quote: 330.0, fee_pct: 0.274 })),
        );
        for amount in [5.0, 200.0, 1_500.0] {
            let q = walk("BRIDGEA", "BRIDGEB", amount, true).expect("bridged");
            let first = walk("BRIDGEA", "XRP", amount, true).expect("first leg");
            let second = walk("XRP", "BRIDGEB", first.receive, true).expect("second leg");
            assert!(close(q.filled, amount), "{amount}: paid {}", q.filled);
            assert!(near(q.receive, second.receive), "{amount}: {} vs {}", q.receive, second.receive);
            assert!(q.bridged > 0.0 && q.clob_levels == 0 && q.from_pool == 0.0, "{q:?}");
            assert_eq!(q.ledger, 8, "the older leg dates the walk");
            assert!(q.floor <= q.vwap);

            let q = walk("BRIDGEA", "BRIDGEB", amount, false).expect("bridged");
            let need = walk("XRP", "BRIDGEB", amount, false).expect("second leg");
            let pay = walk("BRIDGEA", "XRP", need.filled, false).expect("first leg");
            assert!(close(q.receive, amount), "{amount}: received {}", q.receive);
            assert!(near(q.filled, pay.filled), "{amount}: {} vs {}", q.filled, pay.filled);
        }
        put("XRP/SHORTA", levels(4, vec![], vec![(1.0, 100.0)], None));
        put("XRP/SHORTB", levels(4, vec![(1.0, 50.0)], vec![], None));
        let short = walk("SHORTA", "SHORTB", 80.0, true).expect("walks what there is");
        assert!(short.depth_short && close(short.receive, 50.0), "{short:?}");
    }

    #[test]
    fn a_token_pair_takes_its_own_book_only_while_it_pays_more_than_the_bridge() {
        put("XRP/OWNA", levels(5, vec![(0.95, 50_000.0)], vec![(0.951, 50_000.0)], None));
        put("XRP/OWNB", levels(5, vec![(0.90, 50_000.0)], vec![(0.901, 50_000.0)], None));
        put("OWNA/OWNB", levels(5, vec![(0.9470, 1_000.0), (0.9400, 5_000.0)], vec![(0.9480, 1_000.0)], None));
        let bridge = 0.90 / 0.951;

        let small = walk("OWNA", "OWNB", 500.0, true).expect("walks");
        assert!(small.clob_levels == 1 && small.bridged == 0.0, "{small:?}");
        assert!(close(small.receive, 500.0 * 0.9470));

        let large = walk("OWNA", "OWNB", 3_000.0, true).expect("walks");
        assert!(close(large.filled, 3_000.0));
        assert!(close(large.bridged, 2_000.0), "the bridge takes what the own book's second level would have, {}", large.bridged);
        assert!(close(large.receive, 1_000.0 * 0.9470 + 2_000.0 * bridge), "{}", large.receive);
        assert!(close(large.floor, floor_sig(bridge, 9)), "the floor is the bridge's price, not the level it beat: {}", large.floor);

        let reversed = walk("OWNB", "OWNA", 900.0, true).expect("the own book read from its quote side");
        assert!(reversed.clob_levels >= 1, "{reversed:?}");
        assert!(close(reversed.receive, 900.0 / 0.9480), "{}", reversed.receive);
    }

    #[test]
    fn a_token_pair_ladder_merges_its_own_book_with_the_bridge() {
        put("XRP/MERGEA", levels(12, vec![(0.95, 1_000.0)], vec![(0.951, 1_000.0)], None));
        put("XRP/MERGEB", levels(11, vec![(0.90, 1_000.0)], vec![(0.901, 1_000.0)], None));
        put("MERGEA/MERGEB", levels(13, vec![(0.9470, 100.0)], vec![(0.9480, 100.0)], None));
        let (book, via) = oriented("MERGEA", "MERGEB").expect("merged");
        assert!(via);
        assert_eq!(book.ledger, 11);
        assert!(close(book.bids[0].0, 0.9470) && close(book.asks[0].0, 0.9480), "{:?} {:?}", book.bids, book.asks);
        assert!(book.bids.iter().any(|l| close(l.0, 0.90 / 0.951)), "the bridged bid is in the ladder");
        let (flipped, _) = oriented("MERGEB", "MERGEA").expect("merged the other way");
        assert!(close(flipped.bids[0].0, 1.0 / 0.9480) && close(flipped.asks[0].0, 1.0 / 0.9470));
        put("ALONEA/ALONEB", levels(3, vec![(1.0, 10.0)], vec![(1.01, 10.0)], None));
        let (alone, via) = oriented("ALONEA", "ALONEB").expect("own book alone");
        assert!(!via);
        assert_eq!(alone.ledger, 3);
    }

    #[test]
    fn two_pools_priced_alike_fill_the_whole_order() {
        put("XRP/TIEA", levels(6, vec![], vec![(0.5, 10_000_000.0)], None));
        put("XRP/TIEB", levels(6, vec![], vec![], Some(Amm { base: 1_000_000.0, quote: 500_000.0, fee_pct: 0.1 })));
        put("TIEA/TIEB", levels(6, vec![], vec![], Some(Amm { base: 1_000_000.0, quote: 1_000_000.0, fee_pct: 0.1 })));
        let q = walk("TIEA", "TIEB", 10_000.0, true).expect("walks");
        assert!(!q.depth_short && close(q.filled, 10_000.0), "{q:?}");
        assert!(q.bridged > 0.0 && q.from_pool > 0.0, "both pools carry part: {q:?}");
        assert!(q.floor <= q.vwap && q.floor > 0.98, "{q:?}");
    }

    #[test]
    fn a_bridge_leg_with_a_gap_behind_it_leaves_the_floor_at_the_own_book() {
        put("XRP/GAPA", levels(6, vec![], vec![], Some(Amm { base: 2_000_000.0, quote: 1_000_000.0, fee_pct: 0.3 })));
        put("XRP/GAPB", levels(6, vec![(0.5, 500.0), (0.3, 1_000_000.0)], vec![], None));
        put("GAPA/GAPB", levels(6, vec![(0.9965, 1_000_000.0)], vec![], None));
        let q = walk("GAPA", "GAPB", 1_000.0, true).expect("walks");
        assert!(!q.depth_short && close(q.filled, 1_000.0), "{q:?}");
        assert!(q.floor >= 0.9965 * (1.0 - 1e-4), "the floor stays at the own book's price, not the leg's far level: {q:?}");
        assert!(q.receive > 996.0, "{q:?}");
    }

    // The best price first in fine steps across the own side and the bridge
    fn fine(pay: &str, recv: &str, amount: f64, n: usize) -> f64 {
        let mut own = CHANNEL.book(pay, recv).map(|(pair, b)| Side::of(&b, pair == format!("{pay}/{recv}")));
        let mut bridge = match (CHANNEL.book("XRP", pay), CHANNEL.book("XRP", recv)) {
            (Some((_, a)), Some((_, b))) => Some((Side::of(&a, false), Side::of(&b, true))),
            _ => None,
        };
        let dx = amount / n as f64;
        let mut got = 0.0;
        for _ in 0..n {
            let o = own.as_ref().map_or(0.0, |s| s.clone().take(dx, true, 0.0).1);
            let b = bridge.as_ref().map_or(0.0, |(a, b)| {
                let x = a.clone().take(dx, true, 0.0).1;
                b.clone().take(x, true, 0.0).1
            });
            if o <= 0.0 && b <= 0.0 {
                break;
            }
            if o >= b {
                if let Some(s) = own.as_mut() {
                    s.take(dx, true, 0.0);
                }
                got += o;
            } else if let Some((a, bb)) = bridge.as_mut() {
                let x = a.take(dx, true, 0.0).1;
                bb.take(x, true, 0.0);
                got += b;
            }
        }
        got
    }

    #[test]
    fn a_thin_bridge_keeps_carrying_while_it_pays_more_than_the_own_pool() {
        put("XRP/THINA", levels(6, vec![], vec![], Some(Amm { base: 354.0, quote: 655.0, fee_pct: 0.3 })));
        put("XRP/THINB", levels(6, vec![], vec![], Some(Amm { base: 138_000.0, quote: 303_600.0, fee_pct: 0.3 })));
        put("THINA/THINB", levels(6, vec![], vec![], Some(Amm { base: 157.0, quote: 184.0, fee_pct: 0.3 })));
        for amount in [5.0, 20.0, 100.0, 400.0] {
            let q = walk_within("THINA", "THINB", amount, true, 0.0).expect("walks");
            let best = fine("THINA", "THINB", amount, 20_000);
            assert!(!q.depth_short && close(q.filled, amount), "{amount}: {q:?}");
            assert!((q.receive / best - 1.0).abs() < 1e-3, "{amount}: walk {} against {best}", q.receive);
            assert!(q.bridged > 0.0 && q.from_pool > 0.0 && q.floor <= q.vwap, "{amount}: {q:?}");
            let back = walk_within("THINA", "THINB", q.receive, false, 0.0).expect("walks back");
            assert!((back.filled / amount - 1.0).abs() < 1e-3, "{amount}: buying {} back pays {}", q.receive, back.filled);
        }
    }

    #[test]
    fn two_pools_falling_together_fill_a_large_order() {
        put("XRP/FALLA", levels(6, vec![], vec![(0.5, 10_000_000.0)], None));
        put("XRP/FALLB", levels(6, vec![], vec![], Some(Amm { base: 700.0, quote: 350.0, fee_pct: 0.0 })));
        put("FALLA/FALLB", levels(6, vec![], vec![], Some(Amm { base: 157.0, quote: 157.0, fee_pct: 0.0 })));
        for amount in [100.0, 300.0, 1_000.0, 100_000.0] {
            let q = walk_within("FALLA", "FALLB", amount, true, 0.0).expect("walks");
            assert!(!q.depth_short && close(q.filled, amount), "{amount}: {q:?}");
            let best = fine("FALLA", "FALLB", amount, 20_000);
            assert!((q.receive / best - 1.0).abs() < 1e-2, "{amount}: walk {} against {best}", q.receive);
        }
    }

    #[test]
    fn a_pool_beside_a_level_never_wedges_its_side() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for _ in 0..20_000 {
            let a = 10f64.powf(1.0 + 5.0 * next());
            let spot = 0.5 + next();
            let pool = Amm { base: a, quote: a * spot, fee_pct: next() };
            let bids = (0..4).map(|i| (spot * (1.0 - 0.002 * (i as f64 + next())), a * 0.001 * (1.0 + next()))).collect();
            let mut side = Side::of(&levels(1, bids, vec![], Some(pool)), true);
            for _ in 0..64 {
                if side.rate() <= 0.0 {
                    break;
                }
                let want = a * 0.0005 * (1.0 + next());
                let (paid, got) = side.take(want, true, 0.0);
                assert!(paid > 0.0 && got > 0.0, "a priced side gave nothing at pool {a}/{spot}, rate {}", side.rate());
            }
        }
    }

    // a market walk fills what lies within its reach of the best price. pool should probably never be drained past it.
    fn part(pay: &str, recv: &str, amount: f64, best: f64) -> Quote {
        let q = walk(pay, recv, amount, false).expect("a part of the order");
        assert!(q.depth_short && q.receive > 0.0 && q.floor >= best * reach(false) * (1.0 - 1e-4), "{pay}->{recv} {amount}: {q:?}");
        q
    }

    #[test]
    fn a_sell_stops_five_percent_under_the_best_bid_as_a_buy_stops_five_over_the_best_ask() {
        put("XRP/KSIDE", levels(6, vec![], vec![], Some(Amm { base: 10_000.0, quote: 10_000.0, fee_pct: 0.0 })));
        let sell = walk("XRP", "KSIDE", 5_000.0, true).expect("the pool's part");
        assert!(sell.depth_short && close(sell.reach, 0.95) && sell.floor >= 0.95 * (1.0 - 1e-4), "{sell:?}");
        let buy = walk("KSIDE", "XRP", 5_000.0, false).expect("the pool's part");
        assert!(buy.depth_short && close(1.0 / buy.reach, 1.05), "{buy:?}");
    }

    #[test]
    fn buying_more_than_the_pools_hold_never_drains_them() {
        put("XRP/DRYA", levels(6, vec![], vec![(1.0, 10_000_000.0)], None));
        put("XRP/DRYB", levels(6, vec![], vec![], Some(Amm { base: 0.8, quote: 0.6, fee_pct: 0.3 })));
        for amount in [0.5, 100.0] {
            assert!(walk("DRYA", "DRYB", amount, false).is_none(), "a leg of dust reads no offers, as its touch does");
        }

        put("XRP/ZPA", levels(6, vec![], vec![(1.0, 10_000_000.0)], None));
        put("XRP/ZPB", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 40.0, fee_pct: 0.3 })));
        for amount in [39.0, 40.0, 100.0] {
            part("ZPA", "ZPB", amount, 0.8 * 0.997);
        }
        assert!(walk("ZPA", "ZPB", 0.5, false).is_some_and(|q| !q.depth_short), "within the reach the pool fills whole");

        put("XRP/NOSA", levels(6, vec![(1.0, 1_000_000.0)], vec![], None));
        put("XRP/NOSB", levels(6, vec![(1.0, 10_000_000.0)], vec![], None));
        put("NOSA/NOSB", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 40.0, fee_pct: 0.3 })));
        for amount in [39.0, 40.0, 100.0] {
            part("NOSA", "NOSB", amount, 0.8 * 0.997);
        }

        put("XRP/TWOA", levels(6, vec![], vec![(1.0, 10_000_000.0)], None));
        put("XRP/TWOB", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 40.0, fee_pct: 0.3 })));
        put("TWOA/TWOB", levels(6, vec![], vec![], Some(Amm { base: 40.0, quote: 40.0, fee_pct: 0.3 })));
        for amount in [60.0, 100.0] {
            let q = part("TWOA", "TWOB", amount, 0.997);
            assert!(q.from_pool > 0.0 && q.bridged == 0.0, "the bridge's pool starts past the reach {q:?}");
        }
    }

    #[test]
    fn a_bridge_past_what_it_holds_never_drains_its_first_leg() {
        put("XRP/FLGA", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 50.0, fee_pct: 0.3 })));
        put("XRP/FLGB", levels(6, vec![(1.0, 49.9)], vec![], None));
        for amount in [49.8, 49.95] {
            part("FLGA", "FLGB", amount, 0.997);
        }
        assert!(walk("FLGA", "FLGB", 1.0, false).is_some_and(|q| !q.depth_short), "within the reach");

        put("XRP/FLLA", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 50.0, fee_pct: 0.3 })));
        put("XRP/FLLB", levels(6, (0..100).map(|i| (1.0 - 0.005 * i as f64, 1.0)).collect(), vec![], None));
        for amount in [43.8, 43.9] {
            part("FLLA", "FLLB", amount, 0.997);
        }

        put("XRP/FLHA", levels(6, vec![], vec![], Some(Amm { base: 50.0, quote: 50.0, fee_pct: 0.3 })));
        put("XRP/FLHB", levels(6, vec![(1.0, 49.9)], vec![], None));
        put("FLHA/FLHB", levels(6, vec![], vec![], Some(Amm { base: 1_000.0, quote: 1.0, fee_pct: 0.3 })));
        let q = part("FLHA", "FLHB", 50.95, 0.997);
        assert!(q.from_pool == 0.0, "the own pool priced a thousandfold off is out of reach {q:?}");
    }

    // the thin legs as read, a 354 XRP pool beside stale far offers or a ladder of three asks
    fn far_leg(asks: Vec<(f64, f64)>) -> OrderBook {
        levels(6, vec![(0.7876, 19_000.0)], asks, Some(Amm { base: 353.776291, quote: 330.0754706, fee_pct: 0.274 }))
    }

    fn ladder_leg() -> OrderBook {
        levels(6, vec![], vec![(1.86, 40.0), (1.865, 60.0), (1.88, 100.0)], Some(Amm { base: 354.0, quote: 655.0, fee_pct: 0.3 }))
    }

    #[test]
    fn a_buy_the_book_can_fill_and_one_it_cannot_stop_at_the_same_price() {
        put("XRP/KCLIFF", ladder_leg());
        let touch = 354.0 / 655.0 * 0.997;
        let q = walk("KCLIFF", "XRP", 150.0, false).expect("within the offers");
        assert!(!q.depth_short && close(q.receive, 150.0), "{q:?}");
        let (fills, cut) = (part("KCLIFF", "XRP", 300.0, touch), part("KCLIFF", "XRP", 600.0, touch));
        assert!(close(fills.receive, cut.receive) && fills.receive > 205.0 && fills.receive < 212.0, "one reach for both {fills:?} {cut:?}");
        assert!(fills.clob_levels == 3 && close(fills.floor, cut.floor), "{fills:?}");

        put("XRP/KFARB", far_leg(vec![(1.4413, 10.0), (1.4416, 4.53)]));
        let q = walk("XRP", "KFARB", 500.0, true).expect("the pool's part");
        assert!(q.depth_short && q.clob_levels == 0 && q.filled > 5.0 && q.filled < 12.0, "the far bid sits 15% down, out of reach {q:?}");
        let q = walk("KFARB", "XRP", 500.0, false).expect("the pool's part");
        assert!(q.depth_short && q.clob_levels == 0, "the stale asks at 1.4413 sit 54% up, out of reach {q:?}");
    }

    #[test]
    fn a_pool_with_no_offer_behind_it_fills_to_the_reach() {
        put("XRP/KPOOL", far_leg(vec![]));
        let touch = 353.776291 / 330.0754706 * (1.0 - 0.00274);
        for amount in [400.0, 500.0, 2_000.0] {
            let q = part("KPOOL", "XRP", amount, touch);
            assert!(close(q.receive, 8.525982805638469) && q.from_pool > 0.0 && q.clob_levels == 0, "{amount}: {q:?}");
        }
        let q = walk("KPOOL", "XRP", 8.0, false).expect("within the reach");
        assert!(!q.depth_short && close(q.receive, 8.0), "{q:?}");

        put("XRP/KPOOR", levels(6, vec![], (0..40).map(|i| (1.3752 + 0.0001 * i as f64, 5_000.0)).collect(), Some(Amm { base: 1_679_427.563204, quote: 2_314_144.269111297, fee_pct: 0.205 })));
        put("XRP/KPOOE", levels(6, vec![], vec![(1.4413, 10.0)], Some(Amm { base: 353.776291, quote: 330.0754706, fee_pct: 0.274 })));
        let best = 330.0754706 / 353.776291 * (1.0 - 0.00274) / 1.3752;
        let q = part("KPOOR", "KPOOE", 500.0, best);
        assert!(q.bridged > 0.0 && q.receive > 7.0 && q.receive < 9.0, "{q:?}");
    }

    #[test]
    fn a_sell_past_the_second_leg_keeps_its_last_piece() {
        put("XRP/SRSA", levels(6, vec![], vec![], Some(Amm { base: 1_000.0, quote: 1_000.0, fee_pct: 0.3 })));
        put("XRP/SRSB", levels(6, vec![(1.0, 10.0)], vec![], None));
        let q = walk("SRSA", "SRSB", 100.0, true).expect("the bid takes ten");
        assert!(q.depth_short && close(q.receive, 10.0), "{q:?}");
    }

    #[test]
    fn a_pool_with_one_side_under_a_unit_draws_as_the_quote_reads_it() {
        put("XRP/HALFD", levels(1, vec![], vec![], Some(Amm { base: 0.8, quote: 1.10, fee_pct: 0.3 })));
        let (quote, _) = oriented("HALFD", "XRP").expect("a frame");
        let (drawn, _) = shown("HALFD", "XRP").expect("a frame");
        assert!(quote.bids.is_empty() && drawn.bids.is_empty() && drawn.asks.is_empty(), "dust to the quote is dust to the panels");
        put("XRP/HALFE", levels(1, vec![], vec![], Some(Amm { base: 1.03, quote: 0.98, fee_pct: 0.3 })));
        let (quote, _) = oriented("HALFE", "XRP").expect("a frame");
        let (drawn, _) = shown("HALFE", "XRP").expect("a frame");
        assert!(!quote.bids.is_empty() && !drawn.bids.is_empty(), "a pool the quote reads is drawn");
    }

    #[test]
    fn a_book_row_lands_on_the_decimal_it_prints() {
        let rows = display_levels(&[(0.500271, 1.0), (1.23451, 1.0), (123.451, 1.0)], true, 8);
        let printed: Vec<String> = rows.iter().map(|r| r.0.to_string()).collect();
        assert_eq!(printed, vec!["0.50028", "1.2346", "123.46"]);
    }

    #[test]
    fn a_small_pool_keeps_rows_near_its_price_on_both_sides() {
        for x in [1.5, 1.64, 10.0] {
            let book = levels(1, vec![], vec![], Some(Amm { base: x, quote: x, fee_pct: 1.0 }));
            let shown = with_amm_shown(&book);
            assert!(!shown.bids.is_empty() && !shown.asks.is_empty(), "{x}");
            assert!(shown.bids[0].0 > 0.93 && shown.asks[0].0 < 1.08, "{x}: {:?} {:?}", shown.bids[0], shown.asks[0]);
            assert!(shown.asks.iter().map(|l| l.1).sum::<f64>() < x, "{x}: never more than the pool holds");
        }
    }

    #[test]
    fn a_thin_pool_drawn_from_its_other_side_fills_what_it_shows() {
        let raw = levels(1, vec![], vec![], Some(Amm { base: 50.0, quote: 46.6, fee_pct: 0.3 }));
        put("XRP/FLIPT", raw.clone());
        let (drawn, _) = shown("FLIPT", "XRP").expect("drawn");
        let mut cumulative = 0.0;
        for &(price, amount) in drawn.bids.iter().take(10) {
            cumulative += amount;
            let (_, got) = Side::of(&flip(&raw), true).take(cumulative, true, 0.0);
            assert!(got >= cumulative * price * (1.0 - 1e-12), "selling {cumulative} at {price} gives {got}");
        }
    }

    #[test]
    fn the_panels_draw_a_deep_pool_exactly_as_the_quote_reads_it() {
        for (x, y, fee) in [(1_890_000.0, 1_800_000.0, 0.3), (137_991.710991, 131_695.826271, 0.3), (25_000.0, 24_990.0, 0.144), (25_000.0, 25_010.0, 0.144)] {
            let spot = y / x;
            let book = levels(1, vec![(spot * 0.999, 50.0)], vec![(spot * 1.001, 50.0)], Some(Amm { base: x, quote: y, fee_pct: fee }));
            let (quote, shown) = (with_amm(&book), with_amm_shown(&book));
            assert!(quote.bids == shown.bids && quote.asks == shown.asks, "{x}/{y} drew differently");
        }
    }

    #[test]
    fn a_thin_pool_reads_in_rows_of_about_one_base_on_the_panels_only() {
        let book = levels(1, vec![(0.7876, 15_047.0)], vec![(1.4413, 10.0)], Some(Amm { base: 353.776291, quote: 330.0754706, fee_pct: 0.274 }));
        let quote = with_amm(&book);
        let (mid, spread) = mid_and_spread(&quote).expect("two sides");
        assert!((mid - 0.93301).abs() < 1e-4 && (spread - 0.55).abs() < 0.02, "the quote keeps the pool's ticks {mid} {spread}");
        assert!(quote.asks[0].1 < 0.01, "the quote's first tick is the pool's touch");
        let shown = with_amm_shown(&book);
        for side in [&shown.asks, &shown.bids] {
            for &(_, a) in side.iter().take(10) {
                assert!(a > 0.5 && a < 1.5, "a panel row holds about one base, {a}");
            }
        }
        assert!(shown.asks.windows(2).all(|w| w[0].0 < w[1].0) && shown.bids.windows(2).all(|w| w[0].0 > w[1].0));
    }

    #[test]
    fn a_dust_pool_stays_out_of_the_ladder_and_the_touch() {
        let dust = levels(1, vec![], vec![], Some(Amm { base: 0.05446, quote: 0.03667, fee_pct: 1.0 }));
        let ladder = with_amm(&dust);
        assert!(ladder.bids.is_empty() && ladder.asks.is_empty(), "{ladder:?}");
        put("XRP/DUSTA", levels(6, vec![(1.4297, 5_000.0)], vec![(1.4457, 5_000.0)], None));
        put("XRP/DUSTB", levels(6, vec![(0.95349, 5_000.0)], vec![(0.95499, 5_000.0)], None));
        put("DUSTA/DUSTB", levels(6, vec![], vec![], Some(Amm { base: 0.05446, quote: 0.03667, fee_pct: 1.0 })));
        let (book, _) = oriented("DUSTA", "DUSTB").expect("the bridge");
        let bridge_bid = 0.95349 / 1.4457;
        assert!(close(touch(&book).expect("a touch"), bridge_bid), "the touch is the bridge's, not the dust pool's {:?}", book.bids.first());
    }
}
