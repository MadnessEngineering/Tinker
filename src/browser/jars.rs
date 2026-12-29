//! Cookie jars per tab: which store a jar name stands for, which jars a
//! window may use, throwaway jars for tests, and the operations on jars
//! themselves (list, delete) as opposed to the cookies in one.
//!
//! A named jar is a profile's store (`--profile NAME` and jar NAME are the
//! same sign-ins); "default" is WebKit's default store; "temp" asks for a
//! throwaway jar, named temp-1, temp-2… for the rest of its life, which is
//! emptied and removed when its last tab closes.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use tracing::{debug, info, warn};

use super::cookies::{self, Profile};
use super::BrowserEngine;

/// Ask for this jar and get a new, empty one, thrown away with its last tab.
pub const TEMP_JAR: &str = "temp";

/// What throwaway jars wear on the tab strip.
pub const TEMP_JAR_COLOUR: &str = "#8d99ae";

/// "temp-3": the name of a throwaway jar (alive or not).
pub fn is_throwaway(name: &str) -> bool {
    name.strip_prefix("temp-")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The throwaway jars alive this run, and their stores.
#[derive(Default)]
pub struct Throwaway {
    stores: BTreeMap<String, [u8; 16]>,
    made: usize,
}

impl Throwaway {
    fn make(&mut self) -> (String, [u8; 16]) {
        self.made += 1;
        let name = format!("temp-{}", self.made);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = cookies::store_id_for(&format!("throwaway-{}-{}-{}", std::process::id(), nanos, self.made));
        self.stores.insert(name.clone(), id);
        (name, id)
    }

    pub fn names(&self) -> Vec<String> {
        self.stores.keys().cloned().collect()
    }
}

/// Jars to offer: every named jar used before, each throwaway jar `alive`,
/// and any `open` in a tab (one entry per tab), with colours and open-tab
/// counts. The `window`'s own profile isn't one to switch to.
pub fn jar_list(open: Vec<String>, alive: Vec<String>, window: &Profile) -> Vec<Value> {
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    for jar in open {
        *count.entry(jar).or_default() += 1;
    }
    let mut names = cookies::known_jars();
    names.extend(alive);
    names.extend(count.keys().cloned());
    names.sort();
    names.dedup();
    names.retain(|name| Some(name) != window.name.as_ref());
    names
        .into_iter()
        .map(|name| json!({
            "colour": cookies::jar_colour(&name),
            "open": count.get(&name).copied().unwrap_or(0),
            "throwaway": is_throwaway(&name),
            "name": name,
        }))
        .collect()
}

/// Cookie operations about the window's rules rather than one jar's cookies:
/// they always go to the window's keeper, whatever jar is named.
const RULE_OPS: &[&str] = &["rules", "set_rule", "remove_rule", "set_default", "set_admin"];

impl BrowserEngine {
    /// The store, and the rules scope, jar `name` stands for.
    pub(crate) fn jar_profile(&self, name: &str) -> Result<Profile, String> {
        if name == cookies::DEFAULT_JAR {
            return Ok(Profile::default());
        }
        if is_throwaway(name) {
            let id = self.throwaway.lock()
                .map_err(|_| "Failed to lock the throwaway jars".to_string())?
                .stores
                .get(name)
                .copied()
                .ok_or_else(|| format!("throwaway jar {} is gone (its last tab closed); ask for jar \"temp\" to get a new one", name))?;
            return Ok(Profile { name: Some(name.to_string()), store_id: Some(id), ephemeral: true });
        }
        Ok(Profile::named(name))
    }

    /// May this window use jar `name`? An admin window (the default one, or
    /// a profile listed in cookies.admin_profiles) may use any. Others get
    /// throwaway jars and their own: their profile's, and PROFILE.anything.
    /// Otherwise an agent's Tinker could open a tab in the default jar and
    /// be signed in as you.
    pub(crate) fn may_use_jar(&self, name: &str) -> Result<(), String> {
        let admin = self.settings.lock().map(|s| s.cookies.is_admin(&self.profile)).unwrap_or(false);
        if admin || name == TEMP_JAR || is_throwaway(name) {
            return Ok(());
        }
        if let Some(own) = &self.profile.name {
            if name == own || name.starts_with(&format!("{}.", own)) {
                return Ok(());
            }
        }
        Err(format!(
            "profile {} isn't an admin: it can use throwaway jars (temp) and its own ({}), not {}",
            self.profile.label(),
            self.profile.name.as_deref().map(|own| format!("{own}, {own}.NAME")).unwrap_or_else(|| "none".to_string()),
            name
        ))
    }

    /// Ready jar `name` for use: checked, allowed, made if it's "temp" (the
    /// answer is then the new jar's name), recorded with a colour if it's a
    /// named one, and its keeper started so cookie rules apply from the
    /// first cookie.
    pub(crate) fn open_jar(&self, name: &str) -> Result<String, String> {
        let name = cookies::check_jar(name)?;
        self.may_use_jar(&name)?;
        let name = if name == TEMP_JAR {
            let (name, id) = self.throwaway.lock()
                .map_err(|_| "Failed to lock the throwaway jars".to_string())?
                .make();
            // Should this run end before its last tab closes, the next one
            // removes it.
            cookies::remove_store_at_next_launch(id);
            info!("Throwaway jar {}", name);
            name
        } else {
            if name != cookies::DEFAULT_JAR && !is_throwaway(&name) {
                cookies::ensure_jar(&name);
                // In use again: if a delete left its store for the next
                // launch to remove (wiped already), that would take this.
                cookies::unlist_store(cookies::jar_store(&name));
            }
            name
        };
        let profile = self.jar_profile(&name)?;
        if cookies::keeper().is_some() {
            if let Err(e) = cookies::jar_keeper(&name, &profile) {
                warn!("Jar {} has no keeper, so cookie rules won't apply in it: {}", name, e);
            }
        }
        Ok(name)
    }

    /// A tab in jar `name` closed: a throwaway jar with no tabs left is
    /// emptied now and its store removed (or, if WebKit still holds it, at
    /// the next launch).
    pub(crate) fn release_jar_if_unused(&self, name: &str) {
        if !is_throwaway(name) {
            return;
        }
        let in_use = self.tabs.lock()
            .map(|tabs| tabs.get_all_tabs().iter().any(|t| t.jar.as_deref() == Some(name)))
            .unwrap_or(true);
        if in_use {
            return;
        }
        let Ok(profile) = self.jar_profile(name) else { return };
        let Some(id) = self.throwaway.lock().ok().and_then(|mut jars| jars.stores.remove(name)) else { return };
        let name = name.to_string();
        let forget = move |name: String| {
            cookies::drop_jar_keeper(&name);
            #[cfg(target_os = "macos")]
            cookies::remove_store(id, Box::new(move |removed| match removed {
                Ok(()) => {
                    cookies::unlist_store(id);
                    info!("Threw away jar {}", name);
                }
                Err(e) => debug!("Throwaway jar {}'s store goes at the next launch: {}", name, e),
            }));
            #[cfg(not(target_os = "macos"))]
            let _ = (id, name);
        };
        match cookies::jar_keeper(&name, &profile) {
            // Emptied first: the store itself may stay until the web process
            // behind the closed tab lets go of it.
            Ok(keeper) => {
                let after = name.clone();
                keeper.handle(json!({ "op": "wipe" }), Box::new(move |_| forget(after)));
            }
            Err(_) => forget(name),
        }
    }

    /// Every jar (see `jar_list`), with its store, for `tinker ctl jar list`.
    pub(crate) fn jars_json(&self) -> Value {
        let open: Vec<String> = self.tabs.lock()
            .map(|tabs| tabs.get_all_tabs().iter().filter_map(|t| t.jar.clone()).collect())
            .unwrap_or_default();
        let alive = self.throwaway.lock().map(|t| t.names()).unwrap_or_default();
        let mut jars = jar_list(open, alive, &self.profile);
        for jar in jars.iter_mut() {
            let store = jar["name"].as_str()
                .and_then(|name| self.jar_profile(name).ok())
                .and_then(|p| p.store_id)
                .map(|id| cookies::uuid_string(&id));
            jar["store"] = json!(store);
        }
        json!({ "window": self.profile.to_json(), "jars": jars })
    }

    /// Delete a named jar: its store (every cookie and all site data in it)
    /// and its directory. Not the default jar, not this window's own, not one
    /// with tabs open, and not a throwaway one (that goes with its last tab).
    pub(crate) fn delete_jar(&self, request: &Value, reply: Box<dyn FnOnce(Result<Value, String>)>) {
        let checked = (|| -> Result<String, String> {
            let name = request["jar"].as_str().ok_or("delete_jar needs `jar`, the jar's name")?;
            let name = cookies::check_jar(name)?;
            if name == cookies::DEFAULT_JAR || name == TEMP_JAR {
                return Err(format!("jar {} can't be deleted; sign out of sites in it, or wipe it", name));
            }
            if is_throwaway(&name) {
                return Err(format!("{} is a throwaway jar: it goes when its last tab closes", name));
            }
            if Some(&name) == self.profile.name.as_ref() {
                return Err(format!("{} is this window's own jar (--profile {}); quit and delete it from another Tinker", name, name));
            }
            self.may_use_jar(&name)?;
            let open = self.tabs.lock()
                .map(|tabs| tabs.get_all_tabs().iter().filter(|t| t.jar.as_deref() == Some(name.as_str())).count())
                .unwrap_or(0);
            if open > 0 {
                return Err(format!("jar {} has {} open tab{}: close {} first", name, open, if open == 1 { "" } else { "s" }, if open == 1 { "it" } else { "them" }));
            }
            Ok(name)
        })();
        let name = match checked {
            Ok(name) => name,
            Err(e) => return reply(Err(e)),
        };
        // Its own store: a renamed jar's isn't the one its name hashes to.
        let id = cookies::jar_store(&name);
        let profile = Profile::named(&name);
        let dir = cookies::profiles_dir().join(&name);
        let finish = move |store_removed: Result<(), String>| {
            let removed_dir = match std::fs::remove_dir_all(&dir) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return reply(Err(format!("couldn't remove {}: {}", dir.display(), e))),
            };
            let later = match store_removed {
                Ok(()) => false,
                Err(e) => {
                    debug!("Jar {}'s store goes at the next launch: {}", name, e);
                    cookies::remove_store_at_next_launch(id);
                    true
                }
            };
            info!("Deleted jar {}", name);
            reply(Ok(json!({
                "deleted": name,
                "store": cookies::uuid_string(&id),
                "directory_removed": removed_dir,
                "store_removed_at_next_launch": later,
            })));
        };
        // Wiped through WebKit first: removing the store deletes its files,
        // but the network process keeps the jar's cookies in memory, and a
        // store made again under the same name got them back (seen with
        // `jar delete` then a new tab in the jar).
        let jar_name = profile.label();
        let remove = move |wiped: Result<Value, String>| {
            if let Err(e) = wiped {
                warn!("Wiping jar {} before deleting it: {}", jar_name, e);
            }
            cookies::drop_jar_keeper(&jar_name);
            #[cfg(target_os = "macos")]
            cookies::remove_store(id, Box::new(finish));
            #[cfg(not(target_os = "macos"))]
            finish(Err("no per-jar stores on this platform".to_string()));
        };
        match cookies::jar_keeper(&profile.label(), &profile) {
            Ok(keeper) => keeper.handle(json!({ "op": "wipe" }), Box::new(remove)),
            Err(e) => remove(Err(e)),
        }
    }

    /// Rename a named jar. It keeps its store (recorded in its jar.json: the
    /// new name alone would hash to another, empty one), and its directory,
    /// colour, cookie rules (scope profile:OLD), open tabs and recently
    /// closed tabs follow it. Not default, not a throwaway jar, not this
    /// window's own, and not onto a name that's taken.
    pub(crate) fn rename_jar(&self, request: &Value) -> Result<Value, String> {
        let old = cookies::check_jar(request["jar"].as_str().ok_or("rename_jar needs `jar`, the jar's name")?)?;
        let new = cookies::check_jar(request["to"].as_str().ok_or("rename_jar needs `to`, its new name")?)?;
        if old == new {
            return Err(format!("jar {} is called that already", old));
        }
        for name in [&old, &new] {
            if name == cookies::DEFAULT_JAR || name == TEMP_JAR || is_throwaway(name) {
                return Err(format!("{} is a name jars can't be renamed from or to", name));
            }
            if Some(name) == self.profile.name.as_ref() {
                return Err(format!("{} is this window's own jar (--profile {}): rename it from another Tinker", name, name));
            }
            self.may_use_jar(name)?;
        }
        let dir = cookies::profiles_dir();
        let open_in = |name: &str| self.tabs.lock()
            .map(|tabs| tabs.get_all_tabs().iter().filter(|t| t.jar.as_deref() == Some(name)).map(|t| t.id).collect::<Vec<_>>())
            .unwrap_or_default();
        let tabs = open_in(&old);
        if !dir.join(&old).is_dir() && tabs.is_empty() {
            return Err(format!("there's no jar {}", old));
        }
        if dir.join(&new).exists() || !open_in(&new).is_empty() {
            return Err(format!("jar {} exists already: delete it first (tinker ctl jar delete {} --yes), or pick another name", new, new));
        }

        let store = cookies::jar_store(&old);
        cookies::drop_jar_keeper(&old);
        if dir.join(&old).is_dir() {
            std::fs::rename(dir.join(&old), dir.join(&new))
                .map_err(|e| format!("couldn't rename {} to {}: {}", dir.join(&old).display(), new, e))?;
        }
        cookies::set_jar_store(&new, store)?;
        cookies::ensure_jar(&new);

        // Its rules, by scope.
        let moved = {
            let mut settings = self.settings.lock().map_err(|_| "Failed to lock settings".to_string())?;
            let moved = settings.cookies.rename_profile(&old, &new);
            if moved > 0 {
                if let Err(e) = super::settings::save(&super::settings::default_settings_path(), &settings) {
                    warn!("Couldn't save the renamed jar's rules: {}", e);
                }
            }
            moved
        };

        // Its tabs (their views keep the same store) and closed tabs.
        if let Ok(mut all) = self.tabs.lock() {
            for id in &tabs {
                if let Some(tab) = all.get_tab_mut(*id) {
                    tab.jar = Some(new.clone());
                }
            }
        }
        if let Some(ref tab_bar) = self.tab_bar {
            for id in &tabs {
                tab_bar.set_tab_jar(*id as u32, Some(&new));
            }
        }
        if let Ok(mut closed) = self.closed_tabs.lock() {
            for (_, jar) in closed.iter_mut().filter(|(_, jar)| jar.as_deref() == Some(old.as_str())) {
                *jar = Some(new.clone());
            }
        }
        if !tabs.is_empty() && cookies::keeper().is_some() {
            if let Err(e) = cookies::jar_keeper(&new, &Profile::named(&new)) {
                warn!("Jar {} has no keeper, so cookie rules won't apply in it: {}", new, e);
            }
        }
        info!("Renamed jar {} to {}", old, new);
        Ok(json!({
            "renamed": old,
            "to": new,
            "store": cookies::uuid_string(&store),
            "open_tabs": tabs.len(),
            "rules_moved": moved,
        }))
    }

    /// A cookie request (API, MCP, ctl, the Cookies page), routed: jar
    /// operations here, rule operations to the window's keeper, the rest to
    /// the keeper of the jar it names (`jar`), or the window's.
    pub(crate) fn cookie_request(&self, mut request: Value, reply: Box<dyn FnOnce(Result<Value, String>)>) {
        let op = request["op"].as_str().unwrap_or("").to_string();
        match op.as_str() {
            "jars" => return reply(Ok(self.jars_json())),
            "delete_jar" => return self.delete_jar(&request, reply),
            "rename_jar" => return reply(self.rename_jar(&request)),
            _ => {}
        }
        let jar = request.as_object_mut().and_then(|map| map.remove("jar")).and_then(|v| v.as_str().map(str::to_string));
        let keeper = match jar {
            Some(_) if RULE_OPS.contains(&op.as_str()) => cookies::keeper().ok_or_else(|| cookies::UNAVAILABLE.to_string()),
            Some(name) if name == TEMP_JAR => Err("name the throwaway jar (temp-N): \"temp\" makes a new one, for a new tab".to_string()),
            Some(name) => self.open_jar(&name)
                .and_then(|name| self.jar_profile(&name).map(|profile| (name, profile)))
                .and_then(|(name, profile)| cookies::jar_keeper(&name, &profile)),
            None => cookies::keeper().ok_or_else(|| cookies::UNAVAILABLE.to_string()),
        };
        match keeper {
            Ok(keeper) => keeper.handle(request, reply),
            Err(e) => reply(Err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throwaway_names() {
        assert!(is_throwaway("temp-1"));
        assert!(is_throwaway("temp-42"));
        assert!(!is_throwaway("temp"));
        assert!(!is_throwaway("temp-"));
        assert!(!is_throwaway("temp-x"));
        assert!(!is_throwaway("wos31"));
    }

    #[test]
    fn throwaway_jars_get_new_names_and_stores() {
        let mut jars = Throwaway::default();
        let (a, a_id) = jars.make();
        let (b, b_id) = jars.make();
        assert_eq!((a.as_str(), b.as_str()), ("temp-1", "temp-2"));
        assert_ne!(a_id, b_id);
        assert_ne!(a_id, cookies::store_id_for("temp-1"), "not a named jar's store");
        assert_eq!(jars.names(), vec!["temp-1", "temp-2"]);
    }

    fn engine_on(profile: Profile) -> BrowserEngine {
        let mut engine = BrowserEngine::new(false, None, None);
        engine.profile = profile;
        engine
    }

    #[test]
    fn only_admin_windows_use_any_jar() {
        let default = engine_on(Profile::default());
        assert!(default.may_use_jar("wos31").is_ok());
        assert!(default.may_use_jar(cookies::DEFAULT_JAR).is_ok());

        let agent = engine_on(Profile::named("agent-a"));
        assert!(agent.may_use_jar(TEMP_JAR).is_ok());
        assert!(agent.may_use_jar("temp-3").is_ok());
        assert!(agent.may_use_jar("agent-a").is_ok());
        assert!(agent.may_use_jar("agent-a.alice").is_ok());
        assert!(agent.may_use_jar("agent-ab").is_err());
        assert!(agent.may_use_jar("wos31").is_err());
        assert!(agent.may_use_jar(cookies::DEFAULT_JAR).is_err());

        let ephemeral = engine_on(Profile::ephemeral());
        assert!(ephemeral.may_use_jar(TEMP_JAR).is_ok());
        assert!(ephemeral.may_use_jar(cookies::DEFAULT_JAR).is_err());
    }

    #[test]
    fn a_gone_throwaway_jar_is_an_error_not_a_named_jar() {
        let engine = engine_on(Profile::default());
        let err = engine.jar_profile("temp-9").unwrap_err();
        assert!(err.contains("gone"), "{}", err);
        assert_eq!(engine.jar_profile(cookies::DEFAULT_JAR).unwrap().store_id, None);
        // A name no jar on this machine has (the profiles directory is real
        // here): its store is the one its name hashes to.
        let name = "tinker-test-never-made-jar";
        assert_eq!(engine.jar_profile(name).unwrap().store_id, Some(cookies::store_id_for(name)));
    }
}
