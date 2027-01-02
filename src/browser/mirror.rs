//! Mirror mode: in a split, the pane you're in leads and the other panes
//! follow (templates/mirror.js is the page side). This keeps which windows
//! mirror, the follower replies still owed, and what went wrong lately.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// A follower that hasn't answered by now never will (it navigated away).
/// Room for the longest stagger (MAX_DELAY_MS for each of two followers).
const REPLY_WINDOW: Duration = Duration::from_secs(12);

/// The longest stagger between panes, in milliseconds.
pub const MAX_DELAY_MS: u32 = 3000;

/// How long follower number `nth` (1 for the first after the leader) waits
/// before taking an event of `kind`, with `delay_ms` between panes. Scroll
/// doesn't wait: a pane scrolling behind the others looks broken, not paced.
pub fn stagger(nth: usize, delay_ms: u32, kind: &str) -> u32 {
    if kind == "scroll" { 0 } else { delay_ms.min(MAX_DELAY_MS).saturating_mul(nth as u32) }
}

/// Notices kept for `tinker ctl mirror status`.
const NOTICES_KEPT: usize = 20;

/// A follower page that takes focus this soon after a mirrored press into it
/// took it from that press (a canvas or field focuses on mouse-down).
const PRESS_FOCUS_WINDOW: Duration = Duration::from_millis(600);

/// Random spread for mirrored presses, for testing hit areas and timing: up
/// to `px` CSS pixels off the leader's spot each way (kept inside the element
/// the press matched) and up to `ms` more wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spread {
    pub px: u32,
    pub ms: u32,
}

/// One follower's share of a spread gesture: where its press lands off the
/// leader's spot, and how much longer it waits. A press, its drags and its
/// release share one, so the release can't overtake the press.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Nudge {
    pub dx: f64,
    pub dy: f64,
    pub wait_ms: u32,
}

/// A leader's event a follower was asked to land, awaiting its reply.
#[derive(Debug, Clone)]
pub struct Pending {
    pub window: usize,
    pub follower: usize,
    /// The event as the leader reported it.
    pub event: serde_json::Value,
    asked: Instant,
}

impl Pending {
    pub fn new(window: usize, follower: usize, event: serde_json::Value) -> Self {
        Pending { window, follower, event, asked: Instant::now() }
    }
}

#[derive(Debug, Default)]
pub struct Mirror {
    on: HashSet<usize>,
    pending: HashMap<u64, Pending>,
    notices: VecDeque<String>,
    /// When each follower last had a press mirrored into it.
    pressed: HashMap<usize, Instant>,
    /// The spread's seed (reported, so a run can be repeated), the generator
    /// it started, and each follower's nudge for the gesture under way.
    seed: u64,
    rng: u64,
    gestures: HashMap<usize, Nudge>,
    /// Events landed in a follower, and ones that found nothing to land on.
    pub landed: u64,
    pub missed: u64,
}

impl Mirror {
    pub fn is_on(&self, window: usize) -> bool {
        self.on.contains(&window)
    }

    /// Turn mirroring in `window` on or off; true if that changed it.
    pub fn set(&mut self, window: usize, on: bool) -> bool {
        let changed = if on { self.on.insert(window) } else { self.on.remove(&window) };
        if changed && !on {
            self.pending.retain(|_, p| p.window != window);
        }
        changed
    }

    /// Remember that reply `id` is owed, forgetting ones too old to come.
    pub fn expect(&mut self, id: u64, pending: Pending) {
        self.pending.retain(|_, p| p.asked.elapsed() < REPLY_WINDOW);
        self.pending.insert(id, pending);
    }

    /// The event reply `id` answers, once.
    pub fn take(&mut self, id: u64) -> Option<Pending> {
        self.pending.remove(&id)
    }

    /// The same, if tab `follower` is the one asked: another tab's page posting that id leaves
    /// it for the follower, whose answer would otherwise be dropped when it came.
    pub fn take_from(&mut self, id: u64, follower: usize) -> Option<Pending> {
        match self.pending.get(&id) {
            Some(pending) if pending.follower == follower => self.pending.remove(&id),
            _ => None,
        }
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Start the spread's random sequence over from `seed`: the same seed and
    /// the same events give the same nudges.
    pub fn reseed(&mut self, seed: u64) {
        self.seed = seed;
        self.rng = seed;
        self.gestures.clear();
    }

    /// splitmix64: small, fast, and the same everywhere for a given seed.
    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Follower `follower`'s nudge for an event in `phase`: a press draws a
    /// new one, its drags and release reuse it, anything else gets none.
    pub fn nudge(&mut self, follower: usize, phase: &str, spread: Spread) -> Nudge {
        match phase {
            "down" => {
                let nudge = if spread == Spread::default() {
                    Nudge::default()
                } else {
                    let px = spread.px as f64;
                    Nudge {
                        dx: ((self.unit() * 2.0 - 1.0) * px * 10.0).round() / 10.0,
                        dy: ((self.unit() * 2.0 - 1.0) * px * 10.0).round() / 10.0,
                        wait_ms: (self.unit() * (spread.ms as f64 + 1.0)).floor().min(spread.ms as f64) as u32,
                    }
                };
                self.gestures.insert(follower, nudge);
                nudge
            }
            "drag" => self.gestures.get(&follower).copied().unwrap_or_default(),
            "up" => self.gestures.remove(&follower).unwrap_or_default(),
            _ => Nudge::default(),
        }
    }

    /// A press was just mirrored into tab `tab`.
    pub fn pressed(&mut self, tab: usize) {
        self.pressed.insert(tab, Instant::now());
    }

    /// Did tab `tab` have a press mirrored into it moments ago?
    pub fn just_pressed(&self, tab: usize) -> bool {
        self.pressed.get(&tab).is_some_and(|at| at.elapsed() < PRESS_FOCUS_WINDOW)
    }

    pub fn notice(&mut self, text: String) {
        if self.notices.len() == NOTICES_KEPT {
            self.notices.pop_front();
        }
        self.notices.push_back(text);
    }

    /// Recent notices, oldest first.
    pub fn notices(&self) -> Vec<String> {
        self.notices.iter().cloned().collect()
    }
}

/// Does a press in a pane make that pane lead? Only in a mirroring split it's
/// on screen in and doesn't already lead, and only the user's: the real
/// pointer is over it, and no mirrored press just landed there (which would
/// be the press coming back).
pub fn takes_lead(mirroring: bool, in_split: bool, leads: bool, pointer_over: bool, just_pressed: bool) -> bool {
    mirroring && in_split && !leads && pointer_over && !just_pressed
}

/// Where a follower goes when the leader goes to `new` from `leader_was`. A
/// leader that stays on its site takes the follower along on the follower's
/// own site (same path, query and fragment: localhost:3000/x beside
/// example.com/x); one that leaves for another site takes the follower there.
pub fn follow_url(new: &str, leader_was: &str, follower_at: &str) -> String {
    match (url::Url::parse(new), url::Url::parse(leader_was), url::Url::parse(follower_at)) {
        (Ok(new_url), Ok(was), Ok(mut follower))
            if new_url.origin() == was.origin() && follower.origin().is_tuple() && new_url.origin().is_tuple() =>
        {
            follower.set_path(new_url.path());
            follower.set_query(new_url.query());
            follower.set_fragment(new_url.fragment());
            follower.to_string()
        }
        _ => new.to_string(),
    }
}

/// A notice for pane `pane` (1-based) from a follower's reply, or None when
/// it landed cleanly.
pub fn notice_for(pane: usize, reply: &serde_json::Value) -> Option<String> {
    if reply["ok"] == serde_json::Value::Bool(false) {
        let reason = reply["reason"].as_str().unwrap_or("it couldn't follow");
        return Some(format!("Pane {pane}: {reason}"));
    }
    reply["covered"].as_str().map(|covered| format!("Pane {pane}: {covered}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leader_on_its_own_site_takes_followers_along_on_theirs() {
        assert_eq!(
            follow_url("http://localhost:3000/todos?f=open#top", "http://localhost:3000/", "https://madnessinteractive.cc/dashboard"),
            "https://madnessinteractive.cc/todos?f=open#top",
        );
    }

    #[test]
    fn a_leader_leaving_its_site_takes_followers_to_the_same_page() {
        assert_eq!(
            follow_url("https://example.com/a", "http://localhost:3000/", "https://madnessinteractive.cc/"),
            "https://example.com/a",
        );
    }

    #[test]
    fn followers_on_pages_without_an_origin_go_to_the_same_page() {
        assert_eq!(follow_url("https://a.example/x", "https://a.example/", "tinker://newtab/"), "https://a.example/x");
        assert_eq!(follow_url("https://a.example/x", "https://a.example/", "about:blank"), "https://a.example/x");
    }

    #[test]
    fn mirroring_is_per_window_and_forgets_replies_when_turned_off() {
        let mut mirror = Mirror::default();
        assert!(mirror.set(0, true));
        assert!(!mirror.set(0, true), "already on");
        assert!(mirror.is_on(0) && !mirror.is_on(1));
        mirror.expect(7, Pending::new(0, 3, serde_json::json!({})));
        mirror.expect(8, Pending::new(1, 9, serde_json::json!({})));
        assert!(mirror.set(0, false));
        assert!(mirror.take(7).is_none(), "window 0's replies went with it");
        assert_eq!(mirror.take(8).map(|p| p.follower), Some(9));
        assert!(mirror.take(8).is_none(), "a reply is taken once");
    }

    #[test]
    fn a_reply_from_the_wrong_follower_leaves_it_for_the_right_one() {
        let mut mirror = Mirror::default();
        mirror.expect(7, Pending::new(0, 3, serde_json::json!({ "kind": "pointer" })));
        assert!(mirror.take_from(7, 9).is_none(), "tab 9 wasn't asked");
        assert!(mirror.take_from(8, 3).is_none(), "nothing owed under 8");
        assert_eq!(mirror.take_from(7, 3).map(|p| p.follower), Some(3), "still there for tab 3");
        assert!(mirror.take_from(7, 3).is_none(), "and taken once");
    }

    #[test]
    fn a_mirrored_press_explains_focus_only_for_a_moment() {
        let mut mirror = Mirror::default();
        assert!(!mirror.just_pressed(4));
        mirror.pressed(4);
        assert!(mirror.just_pressed(4));
        assert!(!mirror.just_pressed(5));
        mirror.pressed.insert(4, Instant::now() - PRESS_FOCUS_WINDOW * 2);
        assert!(!mirror.just_pressed(4));
    }

    #[test]
    fn each_follower_waits_one_more_step_but_scroll_never_waits() {
        assert_eq!(stagger(1, 400, "pointer"), 400);
        assert_eq!(stagger(2, 400, "wheel"), 800);
        assert_eq!(stagger(2, 400, "scroll"), 0);
        assert_eq!(stagger(1, 0, "pointer"), 0);
        assert_eq!(stagger(2, 60_000, "pointer"), 2 * MAX_DELAY_MS, "capped");
    }

    #[test]
    fn a_spread_repeats_for_its_seed_and_stays_in_bounds() {
        let spread = Spread { px: 6, ms: 200 };
        let run = |seed: u64| {
            let mut mirror = Mirror::default();
            mirror.reseed(seed);
            (0..50).map(|n| mirror.nudge(n % 2, "down", spread)).collect::<Vec<Nudge>>()
        };
        let a = run(42);
        assert_eq!(a, run(42), "same seed, same nudges");
        assert_ne!(a, run(43));
        assert!(a.iter().all(|n| n.dx.abs() <= 6.0 && n.dy.abs() <= 6.0 && n.wait_ms <= 200));
        assert!(a.iter().any(|n| n.dx != 0.0) && a.iter().any(|n| n.wait_ms > 0));
    }

    #[test]
    fn a_gesture_keeps_its_nudge_until_released() {
        let mut mirror = Mirror::default();
        mirror.reseed(7);
        let spread = Spread { px: 10, ms: 300 };
        let press = mirror.nudge(2, "down", spread);
        assert_eq!(mirror.nudge(2, "drag", spread), press);
        assert_eq!(mirror.nudge(2, "up", spread), press);
        assert_eq!(mirror.nudge(2, "up", spread), Nudge::default(), "released");
        assert_eq!(mirror.nudge(2, "move", spread), Nudge::default());
        assert_eq!(mirror.nudge(3, "down", Spread::default()), Nudge::default(), "no spread, no nudge");
    }

    #[test]
    fn only_the_users_press_in_a_follower_takes_the_lead() {
        assert!(takes_lead(true, true, false, true, false));
        assert!(!takes_lead(true, true, false, true, true), "a mirrored press coming back");
        assert!(!takes_lead(true, true, false, false, false), "the pointer is elsewhere");
        assert!(!takes_lead(true, true, true, true, false), "it leads already");
        assert!(!takes_lead(false, true, false, true, false), "not mirroring");
        assert!(!takes_lead(true, false, false, true, false), "not in the split on screen");
    }

    #[test]
    fn notices_keep_the_latest() {
        let mut mirror = Mirror::default();
        for n in 0..25 {
            mirror.notice(format!("n{n}"));
        }
        let kept = mirror.notices();
        assert_eq!(kept.len(), NOTICES_KEPT);
        assert_eq!(kept.first().map(String::as_str), Some("n5"));
        assert_eq!(kept.last().map(String::as_str), Some("n24"));
    }

    #[test]
    fn misses_and_covered_clicks_become_notices() {
        let miss = serde_json::json!({ "ok": false, "reason": "no button \u{201c}Save\u{201d} here" });
        assert_eq!(notice_for(2, &miss).as_deref(), Some("Pane 2: no button \u{201c}Save\u{201d} here"));
        let covered = serde_json::json!({ "ok": true, "x": 1, "covered": "div covers button here" });
        assert_eq!(notice_for(3, &covered).as_deref(), Some("Pane 3: div covers button here"));
        assert_eq!(notice_for(2, &serde_json::json!({ "ok": true, "x": 4 })), None);
    }
}
