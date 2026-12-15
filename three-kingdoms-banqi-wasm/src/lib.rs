//! MistyThreeKingdomsBanqi WebAssembly shim: the in-browser engine for
//! Mistboard's Three Kingdoms banqi analysis panel.
//!
//! The caller feeds the public engine FEN only (the nine fields of
//! `uci::parse_engine_fen`): face-down pieces are covered and the pool is the
//! public per-piece counts, so the engine never learns a hidden identity. An
//! optional `moves m1 m2 ...` suffix replays quiet plies from that FEN, as the
//! UCI `position` command does, so a host can hand over the repetition window.
//!
//! The search is the shipped level (`SearchConfig::level`) with ChanceMix on,
//! as Mistboard's bot levels 2 to 8 play it. `wasm32-unknown-unknown` has no
//! clock, so it runs by node budget only (see the stub in `engine.rs`). It
//! reports one best move and its value, so the panel shows one line.
//!
//! Evaluation is classical unless a host hands over a TKNN v1 network with
//! `set_net` (the bytes of the same file the UCI binary loads by path).

use std::cell::RefCell;
use std::sync::Arc;

use three_kingdoms_banqi_rust::engine::{ChanceMode, Eval, SearchConfig, SearchResult, Searcher};
use three_kingdoms_banqi_rust::nnue::Net;
use three_kingdoms_banqi_rust::uci::{move_to_uci, parse_engine_fen, parse_position};
use three_kingdoms_banqi_rust::State;
use wasm_bindgen::prelude::*;

/// Continuous analysis stops growing its budget here: the last slice is the
/// longest single call the worker makes before it can see a cancel.
pub const SESSION_MAX_NODES: u64 = 32_000_000;

thread_local! {
    static NET: RefCell<Option<Arc<Net>>> = const { RefCell::new(None) };
}

fn current_eval() -> Eval {
    NET.with(|net| match &*net.borrow() {
        Some(net) => Eval::Nnue(net.clone()),
        None => Eval::Classical,
    })
}

/// Load a TKNN v1 network from its bytes; later searches evaluate with it.
/// A file the engine rejects leaves the browser on the classical evaluation
/// (never a previous net) and throws the reason.
#[wasm_bindgen]
pub fn set_net(bytes: &[u8]) -> Result<(), JsValue> {
    load_net(bytes).map_err(|e| JsValue::from_str(&e))
}

fn load_net(bytes: &[u8]) -> Result<(), String> {
    NET.with(|net| *net.borrow_mut() = None);
    let loaded = Net::from_bytes(bytes).map_err(|e| e.to_string())?;
    if !loaded.can_quantize() {
        return Err("network exceeds safe int16 accumulator range".into());
    }
    NET.with(|net| *net.borrow_mut() = Some(Arc::new(loaded)));
    Ok(())
}

/// Back to the classical evaluation.
#[wasm_bindgen]
pub fn clear_net() {
    NET.with(|net| *net.borrow_mut() = None);
}

/// True while a network is loaded.
#[wasm_bindgen]
pub fn has_net() -> bool {
    NET.with(|net| net.borrow().is_some())
}

fn parse(fen: &str) -> Option<State> {
    let parsed = match fen.split_once(" moves") {
        Some((base, moves)) => {
            let moves: Vec<&str> = moves.split_whitespace().collect();
            parse_position(base.trim(), &moves)
        }
        None => parse_engine_fen(fen.trim()),
    };
    parsed.ok()
}

fn run(st: &State, nodes: u64) -> SearchResult {
    let mut config = SearchConfig::level(None);
    config.node_budget = nodes.max(1);
    config.chance_mode = ChanceMode::mix();
    Searcher::new(config.with_eval(current_eval())).search(st)
}

/// `{"nodes":N,"lines":[{"uci":"e3e3","cp":33,"depth":2}],"done":bool}`.
/// `cp` is the search value * 1000 from the seat to move's point of view, the
/// scale the UCI binary prints as `score cp` (a won game is 1000).
fn result_json(result: &SearchResult, done: bool) -> String {
    let lines = match result.best_move {
        Some(m) => format!(
            "{{\"uci\":\"{}\",\"cp\":{},\"depth\":{}}}",
            move_to_uci(m),
            (result.value * 1000.0).round() as i64,
            result.completed_depth
        ),
        None => String::new(),
    };
    format!(
        "{{\"nodes\":{},\"lines\":[{}],\"done\":{}}}",
        result.nodes, lines, done
    )
}

/// One search of a public engine FEN with `nodes` nodes. Returns the JSON
/// above, `{"error":"bad_fen"}` for a FEN the engine rejects, or no lines for a
/// finished game. `multipv` is accepted for the worker protocol and ignored.
#[wasm_bindgen]
pub fn analyze(fen: &str, nodes: u32, _multipv: u32) -> String {
    match parse(fen) {
        Some(st) => result_json(&run(&st, nodes as u64), true),
        None => "{\"error\":\"bad_fen\"}".to_string(),
    }
}

/// Continuous analysis. The search keeps no state between calls, so each
/// `step` searches afresh with twice the previous budget (the first with
/// `nodes`), and reports `done` once a search ends before its budget (it
/// reached a result) or the budget reaches `SESSION_MAX_NODES`.
#[wasm_bindgen]
pub struct AnalysisSession {
    state: State,
    budget: u64,
    done: bool,
    last: Option<String>,
}

#[wasm_bindgen]
impl AnalysisSession {
    #[wasm_bindgen(constructor)]
    pub fn new(fen: &str, _multipv: u32) -> Result<AnalysisSession, JsValue> {
        let state = parse(fen).ok_or_else(|| JsValue::from_str("bad_fen"))?;
        Ok(Self::from_state(state))
    }

    pub fn step(&mut self, nodes: u32) -> String {
        self.advance(nodes as u64)
    }

    #[wasm_bindgen(getter)]
    pub fn done(&self) -> bool {
        self.done
    }
}

impl AnalysisSession {
    fn from_state(state: State) -> Self {
        Self {
            state,
            budget: 0,
            done: false,
            last: None,
        }
    }

    fn advance(&mut self, nodes: u64) -> String {
        if self.done {
            if let Some(last) = &self.last {
                return last.clone();
            }
        }
        self.budget = if self.budget == 0 {
            nodes.max(1)
        } else {
            self.budget.saturating_mul(2)
        }
        .min(SESSION_MAX_NODES);
        let result = run(&self.state, self.budget);
        self.done = result.nodes < self.budget || self.budget >= SESSION_MAX_NODES;
        let json = result_json(&result, self.done);
        self.last = Some(json.clone());
        json
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use three_kingdoms_banqi_rust::uci::engine_fen;

    fn opening() -> String {
        engine_fen(&State::initial())
    }

    fn uci_of(json: &str) -> &str {
        json.split("\"uci\":\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
    }

    #[test]
    fn analyze_reports_one_legal_line() {
        let fen = opening();
        let json = analyze(&fen, 20_000, 3);
        let st = parse_engine_fen(&fen).unwrap();
        let uci = uci_of(&json);
        assert!(
            st.legal_moves().iter().any(|&m| move_to_uci(m) == uci),
            "{json}"
        );
        assert!(json.ends_with("\"done\":true}"), "{json}");
        assert_eq!(json.matches("\"uci\"").count(), 1);
    }

    #[test]
    fn analyze_rejects_a_bad_fen() {
        assert_eq!(analyze("not a fen", 1000, 1), "{\"error\":\"bad_fen\"}");
    }

    #[test]
    fn analyze_matches_the_uci_level_search_at_the_same_budget() {
        // The UCI binary with ChanceMix on and no time cap, as level 7 plays.
        let fen = opening();
        let mut uci = three_kingdoms_banqi_rust::uci::Session::default();
        uci.handle("setoption name ChanceMix value true");
        uci.handle(&format!("position fen {fen}"));
        let out = uci.handle("go nodes 50000 movetime 0");
        let info = &out[0];
        let cp: i64 = info
            .split("score cp ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let best = out[1].strip_prefix("bestmove ").unwrap();
        let json = analyze(&fen, 50_000, 1);
        assert_eq!(uci_of(&json), best, "{json}");
        assert!(json.contains(&format!("\"cp\":{cp},")), "{json} vs {info}");
    }

    #[test]
    fn a_moves_suffix_replays_from_the_fen() {
        let fen = opening();
        assert_eq!(
            analyze(&format!("{fen} moves"), 5_000, 1),
            analyze(&fen, 5_000, 1)
        );
        // A flip is not a replayable ply: its reveal is unknown.
        let flip = move_to_uci(State::initial().legal_moves()[0]);
        assert_eq!(
            analyze(&format!("{fen} moves {flip}"), 5_000, 1),
            "{\"error\":\"bad_fen\"}"
        );
    }

    #[test]
    fn session_doubles_its_budget_and_stops_at_the_cap() {
        let mut session = AnalysisSession::from_state(State::initial());
        session.advance(1_000);
        assert_eq!(session.budget, 1_000);
        session.advance(1_000);
        assert_eq!(session.budget, 2_000);
        assert!(!session.done);
    }

    #[test]
    fn a_rejected_net_leaves_the_classical_evaluation() {
        assert!(load_net(b"not a net").is_err());
        assert!(!has_net());
        clear_net();
        assert!(!has_net());
    }
}
