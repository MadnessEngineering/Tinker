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
}

/// Open tabs in display order. Ids are stable for a tab's lifetime and never
/// reused, so API callers can hold on to them.
#[derive(Default)]
pub struct TabManager {
    tabs: Vec<Tab>,
    active_tab: Option<usize>,
    next_id: usize,
}

impl TabManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a tab and make it the active one.
    pub fn create_tab(&mut self, url: String) -> usize {
        self.create_tab_in(url, None)
    }

    /// Append a tab in cookie jar `jar` (None: the window's) and make it active.
    pub fn create_tab_in(&mut self, url: String, jar: Option<String>) -> usize {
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
        });
        self.active_tab = Some(id);
        id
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

    pub fn get_active_tab(&self) -> Option<&Tab> {
        self.active_tab.and_then(|id| self.get_tab(id))
    }

    pub fn get_active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_tab.and_then(move |id| self.get_tab_mut(id))
    }

    pub fn get_tab(&self, id: usize) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    /// Every tab, in display order.
    pub fn get_all_tabs(&self) -> Vec<&Tab> {
        self.tabs.iter().collect()
    }

    /// Append a tab opened by `opener`'s page (window.open) and make it active.
    /// It lives in the opener's jar, as WebKit gives the popup the opener's store.
    pub fn create_popup_tab(&mut self, url: String, opener: usize) -> usize {
        let jar = self.get_tab(opener).and_then(|t| t.jar.clone());
        let id = self.create_tab_in(url, jar);
        if let Some(tab) = self.get_tab_mut(id) {
            tab.opener = Some(opener);
        }
        id
    }

    /// Close a tab, keeping at least one open. Closing the active tab activates
    /// the tab that opened it if that one is still open, else its right-hand
    /// neighbour, or the left one if it was last.
    pub fn close_tab(&mut self, id: usize) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let closed = self.tabs.remove(index);
        if Some(id) == self.active_tab {
            let opener = closed.opener.filter(|&opener| self.index_of(opener).is_some());
            let next = opener.unwrap_or_else(|| self.tabs[index.min(self.tabs.len() - 1)].id);
            self.active_tab = Some(next);
        }
        true
    }

    pub fn switch_to_tab(&mut self, id: usize) -> bool {
        if self.index_of(id).is_some() {
            self.active_tab = Some(id);
            true
        } else {
            false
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

    pub fn is_active_tab(&self, id: usize) -> bool {
        Some(id) == self.active_tab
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
} 
