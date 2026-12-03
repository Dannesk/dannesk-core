// trade.rs

use serde::{Deserialize, Serialize};

use crate::channel::{CHANNEL, OrderBook};
use crate::utils::liquidity;
use crate::utils::orderbook::{ceil_to, display_levels, floor_sig, floor_to, mid_and_spread, oriented, shown, touch, walk, Quote};

pub const SIGN_PLACES: usize = 6;
pub const BOUND_GUARD_PCT: f64 = 5.0;
pub const FRAME_STALE_LEDGERS: u64 = 2;
const CUSHION_ALPHA: f64 = 0.5;
const CUSHION_MAX: f64 = 0.01;
const QUOTE_LEVELS: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeSide {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeKind {
    Market,
    Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeTif {
    Gtc,
    Ioc,
    Fok,
}

// amount is in the base, limit is quote per base, and side and kind stay None until user picks one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeTicket {
    pub base: String,
    pub quote: String,
    pub side: Option<TradeSide>,
    pub kind: Option<TradeKind>,
    pub amount: String,
    pub limit: Option<f64>,
    pub tif: TradeTif,
}

impl TradeTicket {
    pub fn pay_recv(&self) -> Option<(&str, &str)> {
        Some(match self.side? {
            TradeSide::Sell => (self.base.as_str(), self.quote.as_str()),
            TradeSide::Buy => (self.quote.as_str(), self.base.as_str()),
        })
    }

    // A sell pays exactly the typed amount and a buy receives it
    pub fn anchor_is_pay(&self) -> bool {
        self.side == Some(TradeSide::Sell)
    }
}


#[derive(Clone, Copy)]
struct Order<'a> {
    t: &'a TradeTicket,
    side: TradeSide,
    kind: TradeKind,
}

impl<'a> Order<'a> {
    fn of(t: &'a TradeTicket) -> Option<Self> {
        Some(Order { t, side: t.side?, kind: t.kind? })
    }

    fn pay_recv(&self) -> (&'a str, &'a str) {
        match self.side {
            TradeSide::Sell => (self.t.base.as_str(), self.t.quote.as_str()),
            TradeSide::Buy => (self.t.quote.as_str(), self.t.base.as_str()),
        }
    }

    fn anchor_is_pay(&self) -> bool {
        self.t.anchor_is_pay()
    }

    fn typed(&self) -> f64 {
        self.t.amount.trim().parse().unwrap_or(0.0)
    }

    // rates are receive per pay and displayed prices are quote per base
    fn market_price(&self, internal: f64) -> f64 {
        match self.side {
            TradeSide::Sell => internal,
            TradeSide::Buy => {
                if internal > 0.0 {
                    1.0 / internal
                } else {
                    0.0
                }
            }
        }
    }

    fn internal_limit(&self) -> f64 {
        self.t.limit.map(|l| self.market_price(l)).unwrap_or(0.0)
    }
}

// Desktop's market mode's state against the live book
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Verdict {
    LimitOnly,
    Measuring,
    NoFrame,
    Idle,
    NoDepth,
    Walked { coverage_pct: f64, bound_pct: f64, off_market: bool, unstable: bool },
}


#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TradeQuote {
    pub ticket: TradeTicket,
    pub market_ok: bool,
    // the token whose issuer keeps Market off, so the note can name that issuer
    pub restricted: Option<String>,
    pub require_auth: bool,
    pub global_freeze: bool,
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
    pub book_mid: Option<f64>,
    pub book_spread_pct: Option<f64>,
    pub ledger: u64,
    pub fresh: bool,
    pub verdict: Verdict,
    pub price_row: Option<f64>,
    pub counter: Option<f64>,
    pub route: Option<String>,
    pub pay_asset: String,
    pub receive_asset: String,
    pub pay: Option<String>,
    pub receive: Option<String>,
    pub flags: Vec<String>,
    pub lockable: bool,
    pub max_base: Option<f64>,
    // what the pay side may spend after the fee and a resting order's reserve, which a buy's pay is held to
    pub spendable: Option<f64>,
}

fn frame_ok(frame: u64) -> bool {
    let live = CHANNEL.xrp_node_rx.borrow().ledger_index.unwrap_or(0);
    if frame == 0 || live == 0 {
        return false;
    }
    frame + FRAME_STALE_LEDGERS >= live
}

fn issuer_restricted(book: &OrderBook) -> bool {
    book.require_auth == Some(true) || book.global_freeze == Some(true)
}

// Fixed per pair so the control never flickers with the book's depth on each ledger.
fn market_offered(base: &str, quote: &str) -> bool {
    if base.is_empty() || quote.is_empty() || base == quote {
        return false;
    }
    !oriented(base, quote).is_some_and(|(b, _)| issuer_restricted(&b))
}

// The token whose issuer keeps Market off, read from its own XRP leg
fn restricted_token(base: &str, quote: &str) -> Option<String> {
    [base, quote]
        .into_iter()
        .find(|code| *code != "XRP" && CHANNEL.book("XRP", code).is_some_and(|(_, b)| issuer_restricted(&b)))
        .map(str::to_string)
}

fn quotable(o: Order) -> bool {
    if !market_offered(&o.t.base, &o.t.quote) {
        return false;
    }
    let (pay, recv) = o.pay_recv();
    oriented(pay, recv).is_some_and(|(b, _)| touch(&b).is_some() && frame_ok(b.ledger))
}

// The walk for the typed amount
fn book_quote(o: Order) -> Option<Quote> {
    let (pay, recv) = o.pay_recv();
    let typed = o.typed();
    if typed <= 0.0 {
        let (book, _) = oriented(pay, recv)?;
        let touch = touch(&book)?;
        return Some(Quote {
            vwap: touch,
            floor: touch,
            filled: 0.0,
            receive: 0.0,
            depth_short: false,
            ledger: book.ledger,
            from_pool: 0.0,
            clob_levels: 0,
            bridged: 0.0,
            reach: 0.0,
        });
    }
    let q = walk(pay, recv, typed, o.anchor_is_pay())?;
    frame_ok(q.ledger).then_some(q)
}

fn touch_rate(o: Order) -> f64 {
    let (pay, recv) = o.pay_recv();
    oriented(pay, recv).and_then(|(b, _)| touch(&b)).unwrap_or(0.0)
}

fn tick_size(o: Order) -> Option<u32> {
    let (pay, recv) = o.pay_recv();
    oriented(pay, recv).and_then(|(b, _)| b.tick_size)
}

fn delta_min(tick_size: Option<u32>) -> f64 {
    let by_tick = tick_size
        .filter(|n| (3..=15).contains(n))
        .map(|n| 10f64.powi(-((n as i32) - 1)))
        .unwrap_or(0.0);
    by_tick.max(1e-7)
}

fn cushioned(floor: f64, touch: f64, tick_size: Option<u32>) -> f64 {
    if floor <= 0.0 {
        return 0.0;
    }
    let slope = if touch > 0.0 { ((touch - floor) / touch).max(0.0) } else { 0.0 };
    let d = (CUSHION_ALPHA * slope).clamp(delta_min(tick_size), CUSHION_MAX);
    floor_sig(floor * (1.0 - d), 9)
}

fn bound_vs_mid(o: Order, bound: f64) -> Option<f64> {
    let m = liquidity::market(&o.t.base, &o.t.quote)?;
    if m.mid <= 0.0 || bound <= 0.0 {
        return None;
    }
    Some((o.market_price(bound) - m.mid) / m.mid * 100.0)
}

// the cushion never carries the bound past the walk's reach
fn market_bound(o: Order, q: &Quote) -> f64 {
    cushioned(q.floor, touch_rate(o), tick_size(o)).max(q.reach)
}

// An off-market walk and an unstable book are warnings, never a reason to refuse the order
fn verdict(o: Order) -> Verdict {
    if !market_offered(&o.t.base, &o.t.quote) {
        return Verdict::LimitOnly;
    }
    let Some(m) = liquidity::market(&o.t.base, &o.t.quote) else { return Verdict::Measuring };
    if o.typed() <= 0.0 {
        return Verdict::Idle;
    }
    let (pay, recv) = o.pay_recv();
    let Some((book, _)) = oriented(pay, recv) else { return Verdict::NoFrame };
    if !frame_ok(book.ledger) {
        return Verdict::NoFrame;
    }
    // A side with nothing past dust has no touch to bound the order by, so it reads as no offers
    if touch(&book).is_none() {
        return Verdict::NoDepth;
    }
    let Some(q) = book_quote(o) else { return Verdict::NoDepth };
    let got = if o.anchor_is_pay() { q.filled } else { q.receive };
    let vs_mid = bound_vs_mid(o, market_bound(o, &q));
    Verdict::Walked {
        coverage_pct: coverage_pct(got, o.typed()),
        bound_pct: vs_mid.unwrap_or(0.0),
        off_market: vs_mid.is_some_and(|d| d.abs() > BOUND_GUARD_PCT),
        unstable: !m.stable,
    }
}

fn coverage_pct(got: f64, want: f64) -> f64 {
    if want <= 0.0 {
        return 0.0;
    }
    (got / want * 100.0).clamp(0.0, 100.0)
}

// The internal rate a signature binds...zero while there is none
fn effective_limit(o: Order) -> f64 {
    match o.kind {
        TradeKind::Market => book_quote(o).filter(|_| quotable(o)).map_or(0.0, |q| market_bound(o, &q)),
        TradeKind::Limit => o.internal_limit(),
    }
}

#[derive(Debug, Clone, Copy)]
struct Terms {
    pay: f64,
    receive: f64,
}

fn pays_whole_balance(o: Order) -> bool {
    let (pay, _) = o.pay_recv();
    if pay == "XRP" || !o.anchor_is_pay() {
        return false;
    }
    let (balance, _, _, exact) = CHANNEL.token(pay);
    balance > 0.0 && o.t.amount.trim() == exact
}

// rounds down when typed and up when derived, so bound always favours the signer
fn terms(o: Order, limit: f64) -> Terms {
    if o.anchor_is_pay() {
        let typed = o.typed();
        let pay = if pays_whole_balance(o) { typed } else { floor_to(typed, SIGN_PLACES) };
        let receive = if limit > 0.0 { floor_to(pay * limit, SIGN_PLACES) } else { 0.0 };
        Terms { pay, receive }
    } else {
        let receive = floor_to(o.typed(), SIGN_PLACES);
        let pay = if limit > 0.0 { ceil_to(receive / limit, SIGN_PLACES) } else { 0.0 };
        Terms { pay, receive }
    }
}

fn amount_string(x: f64) -> String {
    let raw = format!("{:.*}", SIGN_PLACES, x);
    raw.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn xrp_fee() -> f64 {
    CHANNEL.xrp_node_rx.borrow().open_ledger_fee.unwrap_or(0) as f64 / 1e6
}

fn per_object_reserve() -> Option<f64> {
    CHANNEL.xrp_node_rx.borrow().reserve_inc.map(|d| d as f64 / 1e6)
}

fn xrp_available() -> Option<f64> {
    let balance = CHANNEL.wallet_balance_rx.borrow().0;
    let node = CHANNEL.xrp_node_rx.borrow();
    let (base, inc) = (node.reserve_base?, node.reserve_inc?);
    let owners = CHANNEL.xrp_account_rx.borrow().owner_count.unwrap_or(0);
    Some(balance - (base as f64 + owners as f64 * inc as f64) / 1e6)
}

fn can_rest(o: Order) -> bool {
    o.kind == TradeKind::Limit && o.t.tif == TradeTif::Gtc
}

fn flags(o: Order) -> Vec<String> {
    let mut flags = match o.kind {
        TradeKind::Market => vec!["tfImmediateOrCancel".to_string()],
        TradeKind::Limit => match o.t.tif {
            TradeTif::Gtc => Vec::new(),
            TradeTif::Ioc => vec!["tfImmediateOrCancel".to_string()],
            TradeTif::Fok => vec!["tfFillOrKill".to_string()],
        },
    };
    if o.anchor_is_pay() {
        flags.push("tfSell".to_string());
    }
    flags
}

// spend, after the fee and the reserve...
fn available_pay(o: Order) -> Option<f64> {
    let (pay, _) = o.pay_recv();
    if pay == "XRP" {
        let owed = xrp_fee() + if can_rest(o) { per_object_reserve()? } else { 0.0 };
        Some((xrp_available()? - owed).max(0.0))
    } else {
        Some(CHANNEL.token(pay).0)
    }
}

// Max is the spendable balance a sell pays, and a buy has none
fn max_base(o: Order) -> Option<f64> {
    if o.anchor_is_pay() { available_pay(o) } else { None }
}

// The pair's own book and pool, then XRP when a token pair's walk went through the bridge
fn route(q: &Quote) -> String {
    let mut parts = Vec::new();
    if q.clob_levels > 0 {
        parts.push("book");
    }
    if q.from_pool > 0.0 {
        parts.push("pool");
    }
    if q.bridged > 0.0 {
        parts.push("XRP");
    }
    if parts.is_empty() {
        parts.push("book");
    }
    let words = parts.join(" + ");
    let mut chars = words.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

pub fn compute(t: &TradeTicket) -> TradeQuote {
    let book = oriented(&t.base, &t.quote);
    // The rows the panels draw come from their own copy...while the mid stays the quote's
    let rows = |levels: &[(f64, f64)], asks: bool| -> Vec<(f64, f64)> {
        display_levels(levels, asks, QUOTE_LEVELS).into_iter().map(|(p, a, _)| (p, a)).collect()
    };
    let (bids, asks) = shown(&t.base, &t.quote).map_or_else(Default::default, |(b, _)| (rows(&b.bids, false), rows(&b.asks, true)));
    let (book_mid, book_spread_pct, ledger, require_auth, global_freeze) = match &book {
        Some((b, _)) => {
            let ms = mid_and_spread(b);
            (
                ms.map(|(m, _)| m),
                ms.map(|(_, s)| s),
                b.ledger,
                b.require_auth == Some(true),
                b.global_freeze == Some(true),
            )
        }
        None => (None, None, 0, false, false),
    };
    let market_ok = market_offered(&t.base, &t.quote);
    let (pay_asset, receive_asset) = t
        .pay_recv()
        .map_or((String::new(), String::new()), |(p, r)| (p.to_string(), r.to_string()));
    let mut quote = TradeQuote {
        ticket: t.clone(),
        market_ok,
        restricted: if market_ok { None } else { restricted_token(&t.base, &t.quote) },
        require_auth,
        global_freeze,
        bids,
        asks,
        book_mid,
        book_spread_pct,
        ledger,
        fresh: frame_ok(ledger),
        verdict: if market_ok { Verdict::Idle } else { Verdict::LimitOnly },
        price_row: None,
        counter: None,
        route: None,
        pay_asset,
        receive_asset,
        pay: None,
        receive: None,
        flags: Vec::new(),
        lockable: false,
        max_base: None,
        spendable: None,
    };
    let Some(o) = Order::of(t) else { return quote };

    let verdict = verdict(o);
    let walked = book_quote(o);
    let limit = effective_limit(o);
    let tm = terms(o, limit);
    let signable = limit > 0.0 && tm.pay > 0.0 && tm.receive > 0.0;

    quote.price_row = match o.kind {
        TradeKind::Market => walked.as_ref().filter(|q| q.vwap > 0.0 && quotable(o)).map(|q| o.market_price(q.vwap)),
        TradeKind::Limit => None,
    };
    quote.counter = match o.kind {
        TradeKind::Market => match (&verdict, &walked) {
            (Verdict::Walked { .. }, Some(q)) => Some(if o.anchor_is_pay() { q.receive } else { q.filled }),
            _ => None,
        },
        TradeKind::Limit => signable.then(|| if o.anchor_is_pay() { tm.receive } else { tm.pay }),
    };
    quote.route = match (o.kind, &verdict, &walked) {
        (TradeKind::Market, Verdict::Walked { .. }, Some(q)) => Some(route(q)),
        _ => None,
    };
    if signable {
        quote.pay = Some(if pays_whole_balance(o) { CHANNEL.token(&quote.pay_asset).3 } else { amount_string(tm.pay) });
        quote.receive = Some(amount_string(tm.receive));
    }
    quote.lockable = signable
        && !quote.global_freeze
        && match o.kind {
            TradeKind::Market => matches!(verdict, Verdict::Walked { .. }),
            TradeKind::Limit => t.limit.is_some(),
        };
    quote.verdict = verdict;
    quote.flags = flags(o);
    quote.max_base = max_base(o);
    quote.spendable = available_pay(o);
    quote
}

// one leg for an XRP pair, and both legs with the pair's own book for a token pair
fn wanted_books(t: &TradeTicket) -> Vec<String> {
    let mut want = Vec::new();
    for leg in [&t.base, &t.quote] {
        if leg != "XRP" {
            want.push(format!("XRP/{leg}"));
        }
    }
    if let Some(own) = crate::utils::tokens::cross_key(&t.base, &t.quote) {
        want.push(own);
    }
    want
}

fn sync_books(subscribed: &mut Vec<String>, ticket: Option<&TradeTicket>) {
    use crate::ws::{rates_send, RatesCommand};
    let wanted = ticket.map(wanted_books).unwrap_or_default();
    for old in subscribed.iter() {
        if !wanted.contains(old) {
            rates_send(RatesCommand::UnsubscribeBook(old.clone()));
        }
    }
    for new in &wanted {
        if !subscribed.contains(new) {
            rates_send(RatesCommand::SubscribeBook(new.clone()));
        }
    }
    *subscribed = wanted;
}


pub async fn quote_task() {
    let mut subscribed: Vec<String> = Vec::new();
    let mut ticket_rx = CHANNEL.trade_ticket_rx.clone();
    let mut book_rx = CHANNEL.orderbook_rx.clone();
    let mut markets_rx = CHANNEL.markets_rx.clone();
    let mut node_rx = CHANNEL.xrp_node_rx.clone();
    let mut tokens_rx = CHANNEL.tokens_rx.clone();
    let mut wallet_rx = CHANNEL.wallet_balance_rx.clone();
    let mut account_rx = CHANNEL.xrp_account_rx.clone();
    loop {
        tokio::select! {
            r = ticket_rx.changed() => { if r.is_err() { return; } }
            r = book_rx.changed() => { if r.is_err() { return; } }
            r = markets_rx.changed() => { if r.is_err() { return; } }
            r = node_rx.changed() => { if r.is_err() { return; } }
            r = tokens_rx.changed() => { if r.is_err() { return; } }
            r = wallet_rx.changed() => { if r.is_err() { return; } }
            r = account_rx.changed() => { if r.is_err() { return; } }
        }
        let ticket = ticket_rx.borrow_and_update().clone();
        sync_books(&mut subscribed, ticket.as_ref());
        book_rx.mark_unchanged();
        markets_rx.mark_unchanged();
        node_rx.mark_unchanged();
        tokens_rx.mark_unchanged();
        wallet_rx.mark_unchanged();
        account_rx.mark_unchanged();
        let quote = ticket.as_ref().map(compute);
        CHANNEL.trade_quote_tx.send_if_modified(|q| {
            if *q == quote {
                false
            } else {
                *q = quote;
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::MarketSummary;

    fn ticket(side: TradeSide, kind: TradeKind, amount: &str, limit: Option<f64>, tif: TradeTif) -> TradeTicket {
        TradeTicket {
            base: "XRP".to_string(),
            quote: "RLUSD".to_string(),
            side: Some(side),
            kind: Some(kind),
            amount: amount.to_string(),
            limit,
            tif,
        }
    }

    fn reversed(mut t: TradeTicket) -> TradeTicket {
        std::mem::swap(&mut t.base, &mut t.quote);
        t
    }

    fn order(t: &TradeTicket) -> Order<'_> {
        Order::of(t).expect("side and kind picked")
    }

    #[test]
    fn a_sell_pays_the_base_and_a_buy_receives_it_whichever_way_the_pair_runs() {
        let sell = ticket(TradeSide::Sell, TradeKind::Limit, "250", Some(1.3004), TradeTif::Gtc);
        assert_eq!(sell.pay_recv(), Some(("XRP", "RLUSD")));
        assert!(sell.anchor_is_pay());
        let buy = ticket(TradeSide::Buy, TradeKind::Limit, "250", Some(1.3004), TradeTif::Gtc);
        assert_eq!(buy.pay_recv(), Some(("RLUSD", "XRP")));
        assert!(!buy.anchor_is_pay());
        assert_eq!(reversed(sell).pay_recv(), Some(("RLUSD", "XRP")));
        assert_eq!(reversed(buy).pay_recv(), Some(("XRP", "RLUSD")));
    }

    #[test]
    fn the_internal_rate_is_receive_per_pay_on_both_sides() {
        let sell = ticket(TradeSide::Sell, TradeKind::Limit, "1000", Some(1.3004), TradeTif::Gtc);
        assert!((order(&sell).internal_limit() - 1.3004).abs() < 1e-12);
        let buy = ticket(TradeSide::Buy, TradeKind::Limit, "1000", Some(1.3004), TradeTif::Gtc);
        let o = order(&buy);
        assert!((o.internal_limit() - 1.0 / 1.3004).abs() < 1e-12);
        assert!((o.market_price(o.internal_limit()) - 1.3004).abs() < 1e-9);
    }

    #[test]
    fn terms_round_against_the_signer_on_the_derived_side() {
        let sell = ticket(TradeSide::Sell, TradeKind::Limit, "1000", Some(1.3004), TradeTif::Gtc);
        let o = order(&sell);
        let tm = terms(o, o.internal_limit());
        assert_eq!(tm.pay, 1000.0);
        assert_eq!(tm.receive, 1300.4);
        let buy = ticket(TradeSide::Buy, TradeKind::Limit, "1000", Some(1.3004), TradeTif::Gtc);
        let o = order(&buy);
        let tm = terms(o, o.internal_limit());
        assert_eq!(tm.receive, 1000.0);
        assert!(tm.pay >= 1300.4 && tm.pay < 1300.400001, "{}", tm.pay);
    }

    #[test]
    fn the_flags_carry_the_tif_and_the_sell_side_carries_tfsell() {
        let f = |side, kind, tif| flags(order(&ticket(side, kind, "1", Some(1.3), tif)));
        assert_eq!(f(TradeSide::Sell, TradeKind::Limit, TradeTif::Gtc), vec!["tfSell".to_string()]);
        assert_eq!(
            f(TradeSide::Sell, TradeKind::Limit, TradeTif::Ioc),
            vec!["tfImmediateOrCancel".to_string(), "tfSell".to_string()]
        );
        assert_eq!(f(TradeSide::Buy, TradeKind::Limit, TradeTif::Fok), vec!["tfFillOrKill".to_string()]);
        assert_eq!(f(TradeSide::Buy, TradeKind::Market, TradeTif::Gtc), vec!["tfImmediateOrCancel".to_string()]);
    }

    #[test]
    fn each_side_signs_its_own_amounts_and_flags_on_either_orientation() {
        let cases: [(&str, TradeSide, f64, (&str, &str), (&str, &str), &[&str]); 4] = [
            ("XRP", TradeSide::Sell, 1.3, ("XRP", "100"), ("RLUSD", "130"), &["tfSell"]),
            ("XRP", TradeSide::Buy, 1.3, ("RLUSD", "130"), ("XRP", "100"), &[]),
            ("RLUSD", TradeSide::Sell, 0.8, ("RLUSD", "100"), ("XRP", "80"), &["tfSell"]),
            ("RLUSD", TradeSide::Buy, 0.8, ("XRP", "80"), ("RLUSD", "100"), &[]),
        ];
        for (base, side, price, gets, pays, want_flags) in cases {
            let mut t = ticket(side, TradeKind::Limit, "100", Some(price), TradeTif::Gtc);
            if base != "XRP" {
                t = reversed(t);
            }
            let q = compute(&t);
            assert_eq!((q.pay_asset.as_str(), q.pay.as_deref().unwrap_or("")), gets, "TakerGets for {side:?} on {base}");
            assert_eq!((q.receive_asset.as_str(), q.receive.as_deref().unwrap_or("")), pays, "TakerPays for {side:?} on {base}");
            assert_eq!(q.flags, want_flags.iter().map(|f| f.to_string()).collect::<Vec<_>>(), "flags for {side:?} on {base}");
            assert!(q.lockable, "{side:?} on {base}");
        }
    }

    #[test]
    fn selling_a_whole_token_balance_signs_the_ledgers_string() {
        CHANNEL.set_token("WHOLETEST", (0.123456789, true, None, "0.123456789".to_string()));
        let mut t = ticket(TradeSide::Sell, TradeKind::Limit, "0.123456789", Some(2.0), TradeTif::Ioc);
        t.base = "WHOLETEST".to_string();
        t.quote = "XRP".to_string();
        let q = compute(&t);
        assert_eq!(q.pay_asset, "WHOLETEST");
        assert_eq!(q.pay.as_deref(), Some("0.123456789"));
        assert_eq!(q.receive.as_deref(), Some("0.246913"));
        assert_eq!(q.flags, vec!["tfImmediateOrCancel".to_string(), "tfSell".to_string()]);
        assert_eq!(q.max_base, Some(0.123456789));
        t.amount = "0.1234567".to_string();
        assert_eq!(compute(&t).pay.as_deref(), Some("0.123456"), "a typed figure is floored to six places");
    }

    #[test]
    fn a_ticket_with_nothing_picked_quotes_only_the_book() {
        let mut t = ticket(TradeSide::Sell, TradeKind::Limit, "100", Some(1.3), TradeTif::Gtc);
        t.side = None;
        t.kind = None;
        let q = compute(&t);
        assert!(q.market_ok);
        assert_eq!(q.pay_asset, "");
        assert!(q.pay.is_none() && q.receive.is_none() && q.flags.is_empty() && q.max_base.is_none());
        assert!(!q.lockable);
        t.side = Some(TradeSide::Sell);
        let q = compute(&t);
        assert_eq!((q.pay_asset.as_str(), q.receive_asset.as_str()), ("XRP", "RLUSD"));
        assert!(!q.lockable, "Review waits for the kind");
        t.side = None;
        t.kind = Some(TradeKind::Limit);
        assert!(!compute(&t).lockable, "Review waits for the side");
    }

    #[test]
    fn a_market_order_far_from_mid_on_an_unstable_book_warns_and_still_locks() {
        const LEDGER: u64 = 900_000_000;
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(LEDGER));
        for code in ["OFFTEST", "NEARTEST"] {
            CHANNEL.orderbook_tx.send_modify(|books| {
                books.insert(
                    format!("XRP/{code}"),
                    OrderBook {
                        ledger: LEDGER,
                        bids: vec![(1.0, 1000.0)],
                        asks: vec![(1.1, 1000.0)],
                        amm: None,
                        require_auth: None,
                        global_freeze: None,
                        tick_size: None,
                    },
                );
            });
        }
        let summary = |mid: f64, holes: u32| MarketSummary { ledger: LEDGER, mid, spread_pct: 10.0, holes, ..Default::default() };
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/OFFTEST".to_string(), summary(2.0, 5));
            m.insert("XRP/NEARTEST".to_string(), summary(1.0, 0));
        });

        let mut t = ticket(TradeSide::Sell, TradeKind::Market, "10", None, TradeTif::Gtc);
        t.quote = "OFFTEST".to_string();
        let q = compute(&t);
        assert!(
            matches!(q.verdict, Verdict::Walked { off_market: true, unstable: true, bound_pct, .. } if bound_pct < -BOUND_GUARD_PCT),
            "{:?}",
            q.verdict
        );
        assert!(q.lockable, "an off-market walk no longer refuses the order");
        assert_eq!(q.pay.as_deref(), Some("10"));
        assert_eq!(q.receive.as_deref(), Some("9.999999"), "the signed bound is still the walk's floor");
        assert_eq!(q.flags, vec!["tfImmediateOrCancel".to_string(), "tfSell".to_string()]);

        t.quote = "NEARTEST".to_string();
        let q = compute(&t);
        assert!(matches!(q.verdict, Verdict::Walked { off_market: false, unstable: false, .. }), "{:?}", q.verdict);
        assert!(q.lockable);

        t.quote = "OFFTEST".to_string();
        t = reversed(t);
        t.amount = "11".to_string();
        let q = compute(&t);
        assert_eq!(q.pay.as_deref(), Some("11"), "selling the reversed pair's base pays exactly what was typed");
        assert_eq!((q.pay_asset.as_str(), q.receive_asset.as_str()), ("OFFTEST", "XRP"));
        assert!(q.flags.contains(&"tfSell".to_string()));
        assert!(q.counter.is_some_and(|c| (c - 10.0).abs() < 1e-9), "{:?}", q.counter);
        assert!(matches!(q.verdict, Verdict::Walked { off_market: true, .. }), "{:?}", q.verdict);
        assert!(q.lockable);
    }

    #[test]
    fn only_a_resting_limit_holds_the_reserve() {
        let rest = |kind, tif| can_rest(order(&ticket(TradeSide::Sell, kind, "1", Some(1.3), tif)));
        assert!(rest(TradeKind::Limit, TradeTif::Gtc));
        assert!(!rest(TradeKind::Limit, TradeTif::Ioc));
        assert!(!rest(TradeKind::Limit, TradeTif::Fok));
        assert!(!rest(TradeKind::Market, TradeTif::Gtc));
    }

    #[test]
    fn the_cushion_stays_between_its_floor_and_its_cap() {
        let tight = cushioned(1.3000, 1.3001, None);
        assert!(tight < 1.3000 && tight > 1.3000 * (1.0 - CUSHION_MAX));
        let wide = cushioned(1.0, 2.0, None);
        assert!((wide - 1.0 * (1.0 - CUSHION_MAX)).abs() < 1e-9);
        assert_eq!(cushioned(0.0, 1.0, None), 0.0);
    }

    #[test]
    fn a_ticket_parses_from_the_apps_json() {
        let json = r#"{"base":"XRP","quote":"RLUSD","side":"sell","kind":"limit","amount":"250","limit":1.3004,"tif":"gtc"}"#;
        let t: TradeTicket = serde_json::from_str(json).unwrap();
        assert_eq!(t.side, Some(TradeSide::Sell));
        assert_eq!(t.kind, Some(TradeKind::Limit));
        assert_eq!(t.tif, TradeTif::Gtc);
        assert_eq!(t.limit, Some(1.3004));
        let market = r#"{"base":"RLUSD","quote":"XRP","side":"buy","kind":"market","amount":"","limit":null,"tif":"gtc"}"#;
        let t: TradeTicket = serde_json::from_str(market).unwrap();
        assert_eq!(t.kind, Some(TradeKind::Market));
        assert_eq!((t.base.as_str(), t.quote.as_str()), ("RLUSD", "XRP"));
        assert_eq!(t.limit, None);
        let fresh = r#"{"base":"XRP","quote":"RLUSD","side":null,"kind":null,"amount":"","limit":null,"tif":"gtc"}"#;
        let t: TradeTicket = serde_json::from_str(fresh).unwrap();
        assert_eq!((t.side, t.kind), (None, None));
    }

    #[test]
    fn the_wire_strings_trim_as_desktops() {
        assert_eq!(amount_string(1300.4), "1300.4");
        assert_eq!(amount_string(250.0), "250");
        assert_eq!(amount_string(floor_to(0.1234567, SIGN_PLACES)), "0.123456");
    }

    const FRESH: u64 = 900_000_000;

    fn book(bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)>, require_auth: Option<bool>) -> OrderBook {
        OrderBook { ledger: FRESH, bids, asks, amm: None, require_auth, global_freeze: None, tick_size: None }
    }

    fn summary(mid: f64) -> MarketSummary {
        MarketSummary { ledger: FRESH, mid, spread_pct: 0.1, bid1: 9_000.0, ask1: 9_000.0, bid5: 9_000.0, ask5: 9_000.0, ..Default::default() }
    }

    fn cross(base: &str, quote: &str, side: TradeSide, amount: &str) -> TradeTicket {
        TradeTicket {
            base: base.to_string(),
            quote: quote.to_string(),
            side: Some(side),
            kind: Some(TradeKind::Market),
            amount: amount.to_string(),
            limit: None,
            tif: TradeTif::Gtc,
        }
    }

    #[test]
    fn a_token_pair_offers_market_and_routes_through_its_own_book_and_xrp() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            books.insert("XRP/MKTA".to_string(), book(vec![(0.95, 50_000.0)], vec![(0.951, 50_000.0)], None));
            books.insert("XRP/MKTB".to_string(), book(vec![(0.90, 50_000.0)], vec![(0.901, 50_000.0)], None));
            books.insert("MKTA/MKTB".to_string(), book(vec![(0.9470, 1_000.0), (0.9400, 5_000.0)], vec![(0.9480, 1_000.0)], None));
        });
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/MKTA".to_string(), summary(0.9505));
            m.insert("XRP/MKTB".to_string(), summary(0.9005));
        });

        let q = compute(&cross("MKTA", "MKTB", TradeSide::Sell, "500"));
        assert!(q.market_ok && q.restricted.is_none());
        assert!(matches!(q.verdict, Verdict::Walked { off_market: false, .. }), "{:?}", q.verdict);
        assert!(q.lockable, "{q:?}");
        assert_eq!(q.route.as_deref(), Some("Book"));
        assert_eq!(q.pay.as_deref(), Some("500"));
        assert_eq!(q.flags, vec!["tfImmediateOrCancel".to_string(), "tfSell".to_string()]);

        let q = compute(&cross("MKTA", "MKTB", TradeSide::Sell, "3000"));
        assert!(q.lockable, "{q:?}");
        assert_eq!(q.route.as_deref(), Some("Book + XRP"), "the bridge beats the own book's second level");

        let q = compute(&cross("MKTB", "MKTA", TradeSide::Buy, "500"));
        assert!(q.market_ok && q.lockable, "{q:?}");
        assert_eq!((q.pay_asset.as_str(), q.receive_asset.as_str()), ("MKTA", "MKTB"));
        assert_eq!(q.receive.as_deref(), Some("500"), "a buy receives exactly the base it names");
    }

    #[test]
    fn a_pair_with_only_a_dust_pool_reads_no_offers() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            let mut dust = book(vec![], vec![], None);
            dust.amm = Some(crate::channel::Amm { base: 0.6, quote: 0.5, fee_pct: 0.3 });
            books.insert("XRP/ZDU".to_string(), dust);
        });
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/ZDU".to_string(), summary(0.83));
        });
        let q = compute(&cross("XRP", "ZDU", TradeSide::Buy, "1"));
        assert_eq!(q.verdict, Verdict::NoDepth, "{q:?}");
        assert!(!q.lockable && q.price_row.is_none(), "{q:?}");
        assert!(delta_min(Some(1)) <= CUSHION_MAX && cushioned(1.0, 1.01, Some(2)) > 0.0, "a stray tick size cannot panic the cushion");
    }

    #[test]
    fn a_buy_past_the_bridge_signs_the_reach_never_a_drained_first_leg() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            let mut first = book(vec![], vec![], None);
            first.amm = Some(crate::channel::Amm { base: 50.0, quote: 50.0, fee_pct: 0.3 });
            books.insert("XRP/RAPC".to_string(), first);
            books.insert("XRP/RAPD".to_string(), book(vec![(1.0, 49.9)], vec![(1.002, 1_000.0)], None));
        });
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/RAPC".to_string(), summary(1.0));
            m.insert("XRP/RAPD".to_string(), summary(1.0));
        });
        let q = compute(&cross("RAPD", "RAPC", TradeSide::Buy, "49.95"));
        let pay: f64 = q.pay.as_deref().and_then(|p| p.parse().ok()).unwrap_or(f64::INFINITY);
        assert!(short(&q) && q.lockable && q.receive.as_deref() == Some("49.95"), "{q:?}");
        assert!(pay <= 49.95 * 1.05 / 0.997 + 1e-6, "signs the reach, never a drained leg's price {pay}");
    }

    fn short(q: &TradeQuote) -> bool {
        matches!(q.verdict, Verdict::Walked { coverage_pct, .. } if coverage_pct < 100.0 - 1e-6)
    }

    fn pays(q: &TradeQuote) -> f64 {
        q.pay.as_deref().and_then(|p| p.parse().ok()).unwrap_or(f64::NAN)
    }

    #[test]
    fn a_market_buy_past_a_pool_with_nothing_behind_it_fills_a_part() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            let mut hole = book(vec![(0.7876, 19_000.0)], vec![], None);
            hole.amm = Some(crate::channel::Amm { base: 353.776291, quote: 330.0754706, fee_pct: 0.274 });
            books.insert("XRP/KHOLE".to_string(), hole);
        });
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/KHOLE".to_string(), summary(0.933014));
        });
        CHANNEL.set_token("KHOLE", (1_000.0, true, None, "1000".to_string()));
        let q = compute(&cross("XRP", "KHOLE", TradeSide::Buy, "500"));
        assert!(short(&q) && q.lockable && q.route.as_deref() == Some("Pool") && q.flags == vec!["tfImmediateOrCancel".to_string()], "{q:?}");
        let touch = 330.0754706 / 353.776291 / (1.0 - 0.00274);
        assert!(q.receive.as_deref() == Some("500") && (pays(&q) / (500.0 * touch * 1.05) - 1.0).abs() < 1e-4, "the whole amount at the reach {q:?}");
        assert!(q.max_base.is_none() && q.spendable == Some(1_000.0), "a buy has no Max and is held to what it pays {q:?}");
    }

    #[test]
    fn a_buy_the_book_can_fill_and_one_it_cannot_sign_the_same_bound() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            let mut leg = book(vec![], vec![(1.86, 40.0), (1.865, 60.0), (1.88, 100.0)], None);
            leg.amm = Some(crate::channel::Amm { base: 354.0, quote: 655.0, fee_pct: 0.3 });
            books.insert("XRP/KLADR".to_string(), leg);
        });
        CHANNEL.markets_tx.send_modify(|m| {
            m.insert("XRP/KLADR".to_string(), summary(1.8503));
        });
        let (fills, cut) = (compute(&cross("XRP", "KLADR", TradeSide::Buy, "300")), compute(&cross("XRP", "KLADR", TradeSide::Buy, "600")));
        assert!(short(&fills) && short(&cut) && fills.lockable && cut.lockable, "{fills:?} {cut:?}");
        assert!((pays(&fills) / 300.0 - pays(&cut) / 600.0).abs() < 1e-5, "one bound for both {fills:?} {cut:?}");
        let ioc = TradeTicket { kind: Some(TradeKind::Limit), limit: Some(2.5), tif: TradeTif::Ioc, ..cross("XRP", "KLADR", TradeSide::Buy, "300") };
        let q = compute(&ioc);
        assert!(q.lockable && q.pay.as_deref() == Some("750"), "a limit still reaches past the cap {q:?}");
    }

    #[test]
    fn max_lives_on_sells_and_a_buy_is_held_to_what_it_pays() {
        CHANNEL.set_token("KGATE", (250.0, true, None, "250".to_string()));
        let mut buy = ticket(TradeSide::Buy, TradeKind::Limit, "100", Some(2.0), TradeTif::Ioc);
        buy.quote = "KGATE".to_string();
        let q = compute(&buy);
        assert!(q.max_base.is_none() && q.spendable == Some(250.0) && q.pay.as_deref() == Some("200"), "{q:?}");
        let q = compute(&TradeTicket { side: Some(TradeSide::Sell), ..reversed(buy) });
        assert!(q.max_base == Some(250.0) && q.spendable == Some(250.0), "{q:?}");
    }

    #[test]
    fn a_restricted_issuer_keeps_market_off_and_names_its_token() {
        CHANNEL.xrp_node_tx.send_modify(|n| n.ledger_index = Some(FRESH));
        CHANNEL.orderbook_tx.send_modify(|books| {
            books.insert("XRP/LOCKA".to_string(), book(vec![(1.0, 100.0)], vec![(1.01, 100.0)], None));
            books.insert("XRP/LOCKB".to_string(), book(vec![(2.0, 100.0)], vec![(2.02, 100.0)], Some(true)));
        });
        let q = compute(&cross("LOCKA", "LOCKB", TradeSide::Sell, "10"));
        assert!(!q.market_ok);
        assert_eq!(q.restricted.as_deref(), Some("LOCKB"));
        assert_eq!(q.verdict, Verdict::LimitOnly);
        assert!(!q.lockable);
        let q = compute(&cross("XRP", "LOCKB", TradeSide::Sell, "10"));
        assert_eq!(q.restricted.as_deref(), Some("LOCKB"));
        let q = compute(&cross("XRP", "LOCKA", TradeSide::Sell, "10"));
        assert!(q.market_ok && q.restricted.is_none());
    }

    #[test]
    fn a_token_pair_holds_its_own_book_beside_both_legs() {
        let t = |base: &str, quote: &str| TradeTicket { base: base.to_string(), quote: quote.to_string(), ..cross("XRP", "RLUSD", TradeSide::Buy, "") };
        assert_eq!(wanted_books(&t("USDC", "RLUSD")), vec!["XRP/USDC", "XRP/RLUSD", "RLUSD/USDC"]);
        assert_eq!(wanted_books(&t("XRP", "RLUSD")), vec!["XRP/RLUSD"]);
        assert_eq!(wanted_books(&t("RLUSD", "XRP")), vec!["XRP/RLUSD"]);
    }

    #[test]
    fn the_route_names_the_book_the_pool_and_the_bridge() {
        let q = |clob_levels: usize, from_pool: f64, bridged: f64| Quote {
            vwap: 1.0,
            floor: 1.0,
            filled: 1.0,
            receive: 1.0,
            depth_short: false,
            ledger: 1,
            from_pool,
            clob_levels,
            bridged,
            reach: 0.0,
        };
        assert_eq!(route(&q(2, 0.0, 0.0)), "Book");
        assert_eq!(route(&q(1, 5.0, 0.0)), "Book + pool");
        assert_eq!(route(&q(0, 5.0, 0.0)), "Pool");
        assert_eq!(route(&q(0, 0.0, 0.0)), "Book");
        assert_eq!(route(&q(3, 0.0, 9.0)), "Book + XRP");
        assert_eq!(route(&q(0, 0.0, 9.0)), "XRP");
        assert_eq!(route(&q(1, 2.0, 9.0)), "Book + pool + XRP");
    }
}
