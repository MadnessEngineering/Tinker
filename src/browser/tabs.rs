use std::collections::HashMap;

use tracing::debug;

/// A tab's state. Plain data, so the tab list can be shared across threads; the
/// webview that shows it belongs to the UI thread (wry's WebView is main-thread
/// only).
#[derive(Debug)]
pub struct Tab {
    pub id: usize,
    pub url: String,
    pub title: String,
    pub history: Vec<String>,
    pub history_index: usize,
    /// The tab whose page opened this one with window.open, so closing it
    /// goes back there (a sign-in popup returns to the page that asked).
    pub opener: Option<usize>,
    /// The cookie jar the tab's page lives in: the WebKit store `--profile
    /// NAME` uses. None is the window's own jar.
    pub jar: Option<String>,
    /// The window it's in (0 is the first window; keys are never reused).
    pub window: usize,
}

/// How a split view lays out its panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side by side.
    #[default]
    Columns,
    /// One above another.
    Rows,
}

/// Tabs of one window shown side by side, in strip order.
#[derive(Debug, Clone, PartialEq)]
pub struct Split {
    pub tabs: Vec<usize>,
    pub axis: SplitAxis,
}

/// The most panes a split shows.
pub const MAX_SPLIT_PANES: usize = 3;

/// Open tabs in display order, in their windows. Ids are stable for a tab's
/// lifetime and never reused, so API callers can hold on to them. Each window
/// has its own active tab; "the active tab" is the focused window's, so
/// callers that act on it follow the window the user (or an agent) is in.
#[derive(Default)]
pub struct TabManager {
    tabs: Vec<Tab>,
    /// Each window's active tab.
    active: HashMap<usize, usize>,
    focused: usize,
    next_id: usize,
    /// The last window key handed out (window 0 needs none).
    last_window: usize,
    /// Each window's split view, if it has one. It shows while the window's
    /// active tab is one of its tabs.
    splits: HashMap<usize, Split>,
}

impl TabManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a tab and make it the active one.
    pub fn create_tab(&mut self, url: String) -> usize {
        self.create_tab_in(url, None)
    }

    /// Append a tab in cookie jar `jar` (None: the window's) to the focused
    /// window and make it active.
    pub fn create_tab_in(&mut self, url: String, jar: Option<String>) -> usize {
        self.create_tab_at(url, jar, self.focused)
    }

    /// Append a tab to `window` and make it that window's active tab; the
    /// window becomes the focused one.
    pub fn create_tab_at(&mut self, url: String, jar: Option<String>, window: usize) -> usize {
        let id = self.next_id;
        self.next_id += 1;

        self.tabs.push(Tab {
            id,
            url: url.clone(),
            title: String::new(),
            history: vec![url],
            history_index: 0,
            opener: None,
            jar,
            window,
        });
        self.active.insert(window, id);
        self.focused = window;
        id
    }

    /// A key for a new window. It exists once a tab is in it.
    pub fn new_window(&mut self) -> usize {
        self.last_window += 1;
        self.last_window
    }

    /// A window key this manager has handed out (window 0 always is), with
    /// tabs or not yet.
    pub fn known_window(&self, window: usize) -> bool {
        window <= self.last_window
    }

    /// Windows with tabs, in the order their first tab was opened.
    pub fn windows(&self) -> Vec<usize> {
        let mut seen = Vec::new();
        for tab in &self.tabs {
            if !seen.contains(&tab.window) {
                seen.push(tab.window);
            }
        }
        seen
    }

    /// A window's tabs, in strip order.
    pub fn tabs_in(&self, window: usize) -> Vec<&Tab> {
        self.tabs.iter().filter(|t| t.window == window).collect()
    }

    pub fn window_of(&self, id: usize) -> Option<usize> {
        self.get_tab(id).map(|t| t.window)
    }

    /// The window "the active tab" is in.
    pub fn focused_window(&self) -> usize {
        self.focused
    }

    /// The user (or a command) moved to `window`. False if it has no tabs.
    pub fn set_focused(&mut self, window: usize) -> bool {
        if self.active.contains_key(&window) {
            self.focused = window;
            true
        } else {
            false
        }
    }

    pub fn active_tab_in(&self, window: usize) -> Option<&Tab> {
        self.active.get(&window).and_then(|id| self.get_tab(*id))
    }

    /// Move tab `id` to the end of `window`'s strip and make it active there
    /// (and that window focused). The window it left gets another active tab.
    pub fn move_tab(&mut self, id: usize, window: usize) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let tab = self.tabs.remove(index);
        let from = tab.window;
        if from == window {
            self.tabs.insert(index, tab);
            return true;
        }
        self.tabs.push(Tab { window, ..tab });
        let partners = self.leave_split(id);
        self.reactivate_preferring(from, id, index, &partners);
        self.active.insert(window, id);
        self.focused = window;
        true
    }

    /// `gone` (once at `index` in the tab list) no longer counts for
    /// `window`: if it was that window's active tab, pick another in it: the
    /// tab that opened it, else its right-hand neighbour, or the left one.
    /// A window left with no tabs is forgotten.
    fn reactivate(&mut self, window: usize, gone: usize, index: usize) {
        self.reactivate_preferring(window, gone, index, &[]);
    }

    /// The same, picking from `partners` first (the tabs `gone` shared a split
    /// with, so the split stays on screen): the first after it, else the last.
    fn reactivate_preferring(&mut self, window: usize, gone: usize, index: usize, partners: &[usize]) {
        if self.active.get(&window) != Some(&gone) {
            return;
        }
        let in_window: Vec<(usize, usize)> = partners.iter()
            .filter_map(|id| self.index_of(*id).filter(|i| self.tabs[*i].window == window).map(|i| (i, *id)))
            .collect();
        let partner = in_window.iter().filter(|(i, _)| *i >= index).min_by_key(|(i, _)| *i)
            .or_else(|| in_window.iter().max_by_key(|(i, _)| *i))
            .map(|(_, id)| *id);
        if let Some(partner) = partner {
            self.active.insert(window, partner);
            return;
        }
        let left: Vec<(usize, usize)> = self.tabs.iter().enumerate()
            .filter(|(_, t)| t.window == window)
            .map(|(i, t)| (i, t.id))
            .collect();
        let next = left.iter().find(|(i, _)| *i >= index).or(left.last()).map(|(_, id)| *id);
        match next {
            Some(next) => {
                self.active.insert(window, next);
            }
            None => {
                self.active.remove(&window);
                if self.focused == window {
                    if let Some(first) = self.tabs.first() {
                        self.focused = first.window;
                    }
                }
            }
        }
    }

    fn index_of(&self, id: usize) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn get_tab_info(&self, id: usize) -> Option<&Tab> {
        self.get_tab(id)
    }

    pub fn get_tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// The focused window's active tab.
    pub fn get_active_tab(&self) -> Option<&Tab> {
        self.active_tab_in(self.focused)
    }

    pub fn get_active_tab_mut(&mut self) -> Option<&mut Tab> {
        let id = self.active.get(&self.focused).copied();
        id.and_then(move |id| self.get_tab_mut(id))
    }

    pub fn get_tab(&self, id: usize) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    /// Every tab, in display order.
    pub fn get_all_tabs(&self) -> Vec<&Tab> {
        self.tabs.iter().collect()
    }

    /// Append a tab opened by `opener`'s page (window.open) and make it active.
    /// It lives in the opener's jar, as WebKit gives the popup the opener's
    /// store, and in the opener's window.
    pub fn create_popup_tab(&mut self, url: String, opener: usize) -> usize {
        let jar = self.get_tab(opener).and_then(|t| t.jar.clone());
        let window = self.window_of(opener).unwrap_or(self.focused);
        let id = self.create_tab_at(url, jar, window);
        if let Some(tab) = self.get_tab_mut(id) {
            tab.opener = Some(opener);
        }
        id
    }

    /// Close a tab, keeping at least one open. Closing a window's active tab
    /// activates, in that window, the tab that opened it if that one is still
    /// there, else its right-hand neighbour, or the left one if it was last.
    pub fn close_tab(&mut self, id: usize) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let closed = self.tabs.remove(index);
        let window = closed.window;
        let partners = self.leave_split(id);
        if self.active.get(&window) == Some(&id) {
            let opener = closed.opener.filter(|&o| self.get_tab(o).is_some_and(|t| t.window == window));
            match opener {
                Some(opener) if partners.is_empty() || partners.contains(&opener) => {
                    self.active.insert(window, opener);
                }
                _ => self.reactivate_preferring(window, id, index, &partners),
            }
        }
        true
    }

    /// Make tab `id` its window's active tab, and its window the focused one.
    pub fn switch_to_tab(&mut self, id: usize) -> bool {
        match self.window_of(id) {
            Some(window) => {
                self.active.insert(window, id);
                self.focused = window;
                true
            }
            None => false,
        }
    }

    /// Push a URL onto a tab's history, discarding any forward history.
    pub fn push_history(&mut self, id: usize, url: String) -> bool {
        if let Some(tab) = self.get_tab_mut(id) {
            // Drop any forward history when navigating to a new URL
            tab.history.truncate(tab.history_index + 1);
            tab.history.push(url.clone());
            tab.history_index = tab.history.len() - 1;
            tab.url = url;
            true
        } else {
            false
        }
    }

    /// Navigate back one step; returns the URL moved to, or None if already at start.
    pub fn go_back(&mut self, id: usize) -> Option<String> {
        if let Some(tab) = self.get_tab_mut(id) {
            if tab.history_index > 0 {
                tab.history_index -= 1;
                let url = tab.history[tab.history_index].clone();
                tab.url = url.clone();
                Some(url)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Navigate forward one step; returns the URL moved to, or None if at end.
    pub fn go_forward(&mut self, id: usize) -> Option<String> {
        if let Some(tab) = self.get_tab_mut(id) {
            if tab.history_index + 1 < tab.history.len() {
                tab.history_index += 1;
                let url = tab.history[tab.history_index].clone();
                tab.url = url.clone();
                Some(url)
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn can_go_back(&self, id: usize) -> bool {
        self.get_tab(id).map(|t| t.history_index > 0).unwrap_or(false)
    }

    pub fn can_go_forward(&self, id: usize) -> bool {
        self.get_tab(id)
            .map(|t| t.history_index + 1 < t.history.len())
            .unwrap_or(false)
    }

    pub fn update_tab_title(&mut self, id: usize, title: String) -> bool {
        if let Some(tab) = self.get_tab_mut(id) {
            tab.title = title;
            true
        } else {
            false
        }
    }

    pub fn update_tab_url(&mut self, id: usize, url: String) -> bool {
        if let Some(tab) = self.get_tab_mut(id) {
            tab.url = url;
            true
        } else {
            false
        }
    }

    pub fn get_tab_mut(&mut self, id: usize) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// Show `ids` side by side in their window, in strip order: two or three
    /// tabs, all in one window. Replaces that window's split. The window's
    /// active tab stays active if it's one of them, else the first becomes
    /// active. Answers the window.
    pub fn set_split(&mut self, ids: &[usize], axis: SplitAxis) -> Result<usize, String> {
        let mut unique: Vec<usize> = Vec::new();
        for &id in ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        if !(2..=MAX_SPLIT_PANES).contains(&unique.len()) {
            return Err(format!("a split shows 2 or 3 tabs, not {}", unique.len()));
        }
        let window = self.window_of(unique[0]).ok_or_else(|| format!("there's no tab {}", unique[0]))?;
        for &id in &unique[1..] {
            match self.window_of(id) {
                Some(w) if w == window => {}
                Some(_) => return Err(format!("tab {} is in another window", id)),
                None => return Err(format!("there's no tab {}", id)),
            }
        }
        let tabs: Vec<usize> = self.tabs.iter().filter(|t| unique.contains(&t.id)).map(|t| t.id).collect();
        if !self.active.get(&window).is_some_and(|active| tabs.contains(active)) {
            self.active.insert(window, tabs[0]);
        }
        self.splits.insert(window, Split { tabs, axis });
        Ok(window)
    }

    /// The tabs a split of `panes` around `window`'s active tab would show:
    /// that tab, then its right-hand neighbours, then its left-hand ones
    /// nearest first. Fewer when the window has fewer tabs.
    pub fn split_candidates(&self, window: usize, panes: usize) -> Vec<usize> {
        let ids: Vec<usize> = self.tabs_in(window).iter().map(|t| t.id).collect();
        let Some(at) = self.active.get(&window).and_then(|active| ids.iter().position(|id| id == active)) else {
            return Vec::new();
        };
        let mut picked = vec![ids[at]];
        picked.extend(ids[at + 1..].iter().copied());
        picked.extend(ids[..at].iter().rev().copied());
        picked.truncate(panes);
        picked
    }

    /// `window`'s split, on screen or not.
    pub fn split_in(&self, window: usize) -> Option<&Split> {
        self.splits.get(&window)
    }

    /// `window`'s split while it's on screen: the window's active tab is one
    /// of its tabs.
    pub fn showing_split(&self, window: usize) -> Option<&Split> {
        let active = self.active.get(&window)?;
        self.splits.get(&window).filter(|split| split.tabs.contains(active))
    }

    /// Back to one tab at a time in `window`. False if it had no split.
    pub fn clear_split(&mut self, window: usize) -> bool {
        self.splits.remove(&window).is_some()
    }

    /// Take tab `id` out of its split (a split left with one tab ends).
    /// Answers the window whose split changed.
    pub fn remove_from_split(&mut self, id: usize) -> Option<usize> {
        let window = self.splits.iter().find(|(_, split)| split.tabs.contains(&id)).map(|(window, _)| *window)?;
        self.leave_split(id);
        Some(window)
    }

    /// Tab `id` leaves its split; answers the tabs it shared it with.
    fn leave_split(&mut self, id: usize) -> Vec<usize> {
        let Some(window) = self.splits.iter().find(|(_, split)| split.tabs.contains(&id)).map(|(window, _)| *window) else {
            return Vec::new();
        };
        let Some(split) = self.splits.get_mut(&window) else { return Vec::new() };
        split.tabs.retain(|t| *t != id);
        let partners = split.tabs.clone();
        if split.tabs.len() < 2 {
            self.splits.remove(&window);
        }
        partners
    }

    /// Is tab `id` its window's active tab (the one showing there)?
    pub fn is_active_tab(&self, id: usize) -> bool {
        self.window_of(id).is_some_and(|window| self.active.get(&window) == Some(&id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tab_creation() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());
        assert_eq!(manager.get_tab_count(), 1);
        
        let tab = manager.get_tab_info(id).unwrap();
        assert_eq!(tab.url, "https://example.com");
    }

    #[test]
    fn test_tab_switching() {
        let mut manager = TabManager::new();
        let id1 = manager.create_tab("https://example1.com".to_string());
        let id2 = manager.create_tab("https://example2.com".to_string());
        
        assert!(manager.switch_to_tab(id1));
        assert_eq!(manager.get_active_tab().unwrap().id, id1);
        
        assert!(manager.switch_to_tab(id2));
        assert_eq!(manager.get_active_tab().unwrap().id, id2);
    }

    #[test]
    fn test_tab_closing() {
        let mut manager = TabManager::new();
        let id1 = manager.create_tab("https://example1.com".to_string());
        let id2 = manager.create_tab("https://example2.com".to_string());
        
        assert!(manager.close_tab(id1));
        assert_eq!(manager.get_tab_count(), 1);
        assert_eq!(manager.get_active_tab().unwrap().id, id2);
    }

    #[test]
    fn closing_a_popup_returns_to_its_opener() {
        let mut manager = TabManager::new();
        let page = manager.create_tab("https://example.com".to_string());
        manager.create_tab("https://elsewhere.example".to_string());
        let popup = manager.create_popup_tab("https://accounts.example/select".to_string(), page);
        assert_eq!(manager.get_active_tab().unwrap().id, popup);

        assert!(manager.close_tab(popup));
        assert_eq!(manager.get_active_tab().unwrap().id, page);
    }

    #[test]
    fn closing_a_popup_whose_opener_is_gone_falls_back_to_a_neighbour() {
        let mut manager = TabManager::new();
        let page = manager.create_tab("https://example.com".to_string());
        let other = manager.create_tab("https://elsewhere.example".to_string());
        let popup = manager.create_popup_tab("https://accounts.example/select".to_string(), page);
        assert!(manager.close_tab(page));
        assert!(manager.switch_to_tab(popup));

        assert!(manager.close_tab(popup));
        assert_eq!(manager.get_active_tab().unwrap().id, other);
    }

    #[test]
    fn a_popup_lives_in_its_openers_jar() {
        let mut manager = TabManager::new();
        let page = manager.create_tab_in("https://web.example".to_string(), Some("wos31".to_string()));
        let plain = manager.create_tab("https://example.com".to_string());
        let popup = manager.create_popup_tab("https://accounts.example/select".to_string(), page);
        assert_eq!(manager.get_tab(popup).unwrap().jar.as_deref(), Some("wos31"));
        assert_eq!(manager.get_tab(plain).unwrap().jar, None);
    }

    #[test]
    fn windows_have_their_own_tabs_and_active_tab() {
        let mut manager = TabManager::new();
        let a = manager.create_tab("https://a.example".to_string());
        let b = manager.create_tab("https://b.example".to_string());
        let w = manager.new_window();
        let c = manager.create_tab_at("https://c.example".to_string(), Some("wos32".to_string()), w);
        assert_eq!(manager.windows(), vec![0, w]);
        assert_eq!(manager.focused_window(), w, "a tab opened into a window focuses it");
        assert_eq!(manager.get_active_tab().unwrap().id, c);
        assert_eq!(manager.active_tab_in(0).unwrap().id, b);
        assert!(manager.is_active_tab(b) && manager.is_active_tab(c) && !manager.is_active_tab(a));
        assert_eq!(manager.tabs_in(0).iter().map(|t| t.id).collect::<Vec<_>>(), vec![a, b]);

        // Switching to a tab focuses its window.
        assert!(manager.switch_to_tab(a));
        assert_eq!(manager.focused_window(), 0);
        assert_eq!(manager.get_active_tab().unwrap().id, a);
        assert_eq!(manager.active_tab_in(w).unwrap().id, c, "the other window keeps its tab");
    }

    #[test]
    fn closing_picks_the_next_tab_in_the_same_window() {
        let mut manager = TabManager::new();
        let a = manager.create_tab("https://a.example".to_string());
        let w = manager.new_window();
        let c = manager.create_tab_at("https://c.example".to_string(), None, w);
        let d = manager.create_tab_at("https://d.example".to_string(), None, w);
        let b = manager.create_tab_at("https://b.example".to_string(), None, 0);
        assert!(manager.switch_to_tab(d));
        assert!(manager.close_tab(d));
        assert_eq!(manager.active_tab_in(w).unwrap().id, c, "not b, in the other window");
        assert_eq!(manager.active_tab_in(0).unwrap().id, b);

        // A window's last tab gone: the window is too, and focus moves on.
        assert!(manager.close_tab(c));
        assert_eq!(manager.windows(), vec![0]);
        assert_eq!(manager.focused_window(), 0);
        assert!(!manager.set_focused(w), "nothing to focus there");
        assert_eq!(manager.tabs_in(0).len(), 2);
        let _ = a;
    }

    #[test]
    fn moving_a_tab_takes_it_to_the_end_of_the_new_window() {
        let mut manager = TabManager::new();
        let a = manager.create_tab("https://a.example".to_string());
        let b = manager.create_tab("https://b.example".to_string());
        let c = manager.create_tab("https://c.example".to_string());
        assert!(manager.switch_to_tab(b));
        let w = manager.new_window();
        assert!(manager.move_tab(b, w));
        assert_eq!(manager.window_of(b), Some(w));
        assert_eq!(manager.focused_window(), w);
        assert_eq!(manager.get_active_tab().unwrap().id, b);
        assert_eq!(manager.active_tab_in(0).unwrap().id, c, "its right-hand neighbour takes over");
        assert_eq!(manager.tabs_in(0).iter().map(|t| t.id).collect::<Vec<_>>(), vec![a, c]);
        // And back.
        assert!(manager.move_tab(b, 0));
        assert_eq!(manager.windows(), vec![0]);
        assert_eq!(manager.tabs_in(0).iter().map(|t| t.id).collect::<Vec<_>>(), vec![a, c, b]);
    }

    #[test]
    fn a_popup_opens_in_its_openers_window() {
        let mut manager = TabManager::new();
        manager.create_tab("https://a.example".to_string());
        let w = manager.new_window();
        let page = manager.create_tab_at("https://game.example".to_string(), Some("wos31".to_string()), w);
        assert!(manager.switch_to_tab(0));
        let popup = manager.create_popup_tab("https://accounts.example/".to_string(), page);
        assert_eq!(manager.window_of(popup), Some(w));
        assert_eq!(manager.focused_window(), w);
        assert!(manager.close_tab(popup));
        assert_eq!(manager.active_tab_in(w).unwrap().id, page, "back to the page that opened it");
    }

    #[test]
    fn test_tab_title_update() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());
        
        assert!(manager.update_tab_title(id, "New Title".to_string()));
        assert_eq!(manager.get_tab_info(id).unwrap().title, "New Title");
    }

    #[test]
    fn test_tab_url_update() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());
        
        assert!(manager.update_tab_url(id, "https://new-url.com".to_string()));
        assert_eq!(manager.get_tab_info(id).unwrap().url, "https://new-url.com");
    }

    #[test]
    fn test_history_push_and_back() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());

        manager.push_history(id, "https://example.com/page1".to_string());
        manager.push_history(id, "https://example.com/page2".to_string());

        assert!(manager.can_go_back(id));
        assert!(!manager.can_go_forward(id));

        let url = manager.go_back(id).unwrap();
        assert_eq!(url, "https://example.com/page1");
        assert_eq!(manager.get_tab_info(id).unwrap().url, "https://example.com/page1");

        let url = manager.go_back(id).unwrap();
        assert_eq!(url, "https://example.com");
        assert!(!manager.can_go_back(id));

        // At the start — go_back returns None
        assert!(manager.go_back(id).is_none());
    }

    #[test]
    fn test_history_forward() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());
        manager.push_history(id, "https://example.com/page1".to_string());
        manager.push_history(id, "https://example.com/page2".to_string());

        manager.go_back(id);
        manager.go_back(id);

        assert!(manager.can_go_forward(id));
        let url = manager.go_forward(id).unwrap();
        assert_eq!(url, "https://example.com/page1");

        let url = manager.go_forward(id).unwrap();
        assert_eq!(url, "https://example.com/page2");
        assert!(!manager.can_go_forward(id));
        assert!(manager.go_forward(id).is_none());
    }

    #[test]
    fn test_history_truncates_on_new_navigate() {
        let mut manager = TabManager::new();
        let id = manager.create_tab("https://example.com".to_string());
        manager.push_history(id, "https://example.com/a".to_string());
        manager.push_history(id, "https://example.com/b".to_string());

        // Go back to /a, then navigate to /c — /b should be dropped
        manager.go_back(id);
        manager.push_history(id, "https://example.com/c".to_string());

        assert!(!manager.can_go_forward(id));
        let url = manager.go_back(id).unwrap();
        assert_eq!(url, "https://example.com/a");
    }

    #[test]
    fn tabs_keep_their_order_and_ids() {
        let mut manager = TabManager::new();
        let ids: Vec<usize> = (0..4).map(|i| manager.create_tab(format!("https://example.com/{}", i))).collect();
        assert!(manager.close_tab(ids[1]));
        let order: Vec<usize> = manager.get_all_tabs().iter().map(|t| t.id).collect();
        assert_eq!(order, vec![ids[0], ids[2], ids[3]]);
        // Ids are never reused.
        let next = manager.create_tab("https://example.com/new".to_string());
        assert!(!ids.contains(&next));
        assert_eq!(manager.get_all_tabs().last().unwrap().id, next);
    }

    #[test]
    fn closing_the_active_tab_activates_its_neighbour() {
        let mut manager = TabManager::new();
        let a = manager.create_tab("https://a.example".to_string());
        let b = manager.create_tab("https://b.example".to_string());
        let c = manager.create_tab("https://c.example".to_string());

        manager.switch_to_tab(b);
        assert!(manager.close_tab(b));
        assert_eq!(manager.get_active_tab().unwrap().id, c, "right-hand neighbour");

        assert!(manager.close_tab(c));
        assert_eq!(manager.get_active_tab().unwrap().id, a, "left when it was last");

        assert!(!manager.close_tab(a), "the last tab stays");
    }

    #[test]
    fn closing_a_background_tab_keeps_the_active_one() {
        let mut manager = TabManager::new();
        let a = manager.create_tab("https://a.example".to_string());
        let b = manager.create_tab("https://b.example".to_string());
        manager.switch_to_tab(a);
        assert!(manager.close_tab(b));
        assert_eq!(manager.get_active_tab().unwrap().id, a);
    }

    #[test]
    fn test_get_all_tabs() {
        let mut manager = TabManager::new();
        let id1 = manager.create_tab("https://example1.com".to_string());
        let id2 = manager.create_tab("https://example2.com".to_string());
        
        let tabs = manager.get_all_tabs();
        assert_eq!(tabs.len(), 2);
        assert!(tabs.iter().any(|tab| tab.id == id1));
        assert!(tabs.iter().any(|tab| tab.id == id2));
    }

    fn five_tabs() -> (TabManager, Vec<usize>) {
        let mut manager = TabManager::new();
        let ids = (0..5).map(|n| manager.create_tab(format!("https://{n}.example"))).collect();
        (manager, ids)
    }

    #[test]
    fn split_candidates_take_right_neighbours_then_left() {
        let (mut manager, ids) = five_tabs();
        manager.switch_to_tab(ids[1]);
        assert_eq!(manager.split_candidates(0, 2), vec![ids[1], ids[2]]);
        assert_eq!(manager.split_candidates(0, 3), vec![ids[1], ids[2], ids[3]]);
        manager.switch_to_tab(ids[4]);
        assert_eq!(manager.split_candidates(0, 3), vec![ids[4], ids[3], ids[2]], "the last tab looks left, nearest first");
    }

    #[test]
    fn a_split_keeps_strip_order_and_the_active_tab() {
        let (mut manager, ids) = five_tabs();
        manager.switch_to_tab(ids[3]);
        let window = manager.set_split(&[ids[3], ids[0], ids[3]], SplitAxis::Columns).unwrap();
        assert_eq!(window, 0);
        assert_eq!(manager.split_in(0).unwrap().tabs, vec![ids[0], ids[3]], "strip order, duplicates dropped");
        assert_eq!(manager.get_active_tab().unwrap().id, ids[3]);
        assert!(manager.showing_split(0).is_some());

        manager.switch_to_tab(ids[1]);
        assert!(manager.showing_split(0).is_none(), "a tab outside the split shows alone");
        assert!(manager.split_in(0).is_some(), "and the split waits for a member to come back");
    }

    #[test]
    fn a_split_activates_its_first_tab_when_the_active_one_is_outside() {
        let (mut manager, ids) = five_tabs();
        manager.set_split(&[ids[2], ids[1]], SplitAxis::Rows).unwrap();
        assert_eq!(manager.get_active_tab().unwrap().id, ids[1]);
        assert_eq!(manager.split_in(0).unwrap().axis, SplitAxis::Rows);
    }

    #[test]
    fn splits_refuse_wrong_sizes_and_other_windows() {
        let (mut manager, ids) = five_tabs();
        assert!(manager.set_split(&[ids[0]], SplitAxis::Columns).is_err());
        assert!(manager.set_split(&ids[..4], SplitAxis::Columns).is_err());
        assert!(manager.set_split(&[ids[0], 99], SplitAxis::Columns).is_err());
        let w = manager.new_window();
        let far = manager.create_tab_at("https://far.example".to_string(), None, w);
        assert!(manager.set_split(&[ids[0], far], SplitAxis::Columns).is_err());
    }

    #[test]
    fn closing_a_split_tab_keeps_the_split_on_screen() {
        let (mut manager, ids) = five_tabs();
        manager.switch_to_tab(ids[1]);
        manager.set_split(&[ids[1], ids[3], ids[4]], SplitAxis::Columns).unwrap();

        assert!(manager.close_tab(ids[1]));
        assert_eq!(manager.split_in(0).unwrap().tabs, vec![ids[3], ids[4]]);
        assert_eq!(manager.get_active_tab().unwrap().id, ids[3], "a partner, not the strip neighbour ids[2]");

        assert!(manager.close_tab(ids[4]));
        assert!(manager.split_in(0).is_none(), "one tab left is no split");
        assert_eq!(manager.get_active_tab().unwrap().id, ids[3]);
    }

    #[test]
    fn a_tab_moved_to_another_window_leaves_its_split() {
        let (mut manager, ids) = five_tabs();
        manager.switch_to_tab(ids[0]);
        manager.set_split(&[ids[0], ids[1], ids[2]], SplitAxis::Columns).unwrap();
        let w = manager.new_window();
        manager.create_tab_at("https://far.example".to_string(), None, w);

        assert!(manager.move_tab(ids[0], w));
        assert_eq!(manager.split_in(0).unwrap().tabs, vec![ids[1], ids[2]]);
        assert_eq!(manager.active_tab_in(0).unwrap().id, ids[1]);
        assert_eq!(manager.remove_from_split(ids[2]), Some(0));
        assert!(manager.split_in(0).is_none());
        assert_eq!(manager.remove_from_split(ids[2]), None);
    }
}
