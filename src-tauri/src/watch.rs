// File watching: watch mounted library folders and, after a quiet debounce
// window, rescan the changed library and notify the frontend ("dataset-changed").

use crate::db::Db;
use crate::index;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

const DEBOUNCE: Duration = Duration::from_millis(1200);

/// Active watchers keyed by library id.
pub struct Watchers(pub Mutex<HashMap<String, RecommendedWatcher>>);

/// Channel that file-change events push library ids into.
pub struct WatchTx(pub Sender<(String, Instant)>);

pub(crate) fn remember_event(dirty: &mut HashMap<String, Instant>, id: String, event: Instant) {
    dirty.entry(id).and_modify(|latest| *latest = (*latest).max(event)).or_insert(event);
}

/// Spawn the debouncer thread; returns the sender watchers push lib ids into.
pub fn spawn_debouncer(app: AppHandle) -> Sender<(String, Instant)> {
    let (tx, rx) = channel::<(String, Instant)>();
    std::thread::spawn(move || {
        let mut dirty: HashMap<String, Instant> = HashMap::new();
        loop {
            if dirty.is_empty() {
                match rx.recv() {
                    Ok((id, event)) => { remember_event(&mut dirty, id, event); }
                    Err(_) => break,
                }
            }
            // Also wait when retrying busy libraries: never spin, and never
            // block indefinitely waiting for another file event.
            loop {
                match rx.recv_timeout(DEBOUNCE) {
                    Ok((id, event)) => { remember_event(&mut dirty, id, event); }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            let mut retry = HashMap::new();
            for (id, event) in dirty.drain() {
                let path: Option<String> = app.try_state::<Db>().and_then(|db| {
                    db.0.lock().ok().and_then(|c| {
                        c.query_row("SELECT path FROM libraries WHERE id=?1", [&id], |r| r.get::<_, String>(0)).ok()
                    })
                });
                let flags = app.state::<index::ScanFlags>();
                match flags.watcher_decision(&id, event, path.is_some()) {
                    index::WatchDecision::Retry => { retry.insert(id, event); }
                    index::WatchDecision::Claimed(cancel) => {
                        index::do_scan(&app, &id, std::path::Path::new(path.as_ref().unwrap()), cancel.clone(), false);
                        flags.release(&id, &cancel);
                    }
                    index::WatchDecision::Drop => {}
                }
            }
            dirty = retry;
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_id_keeps_newest_event_even_if_delivered_out_of_order() {
        let base = Instant::now();
        let mut dirty = HashMap::new();
        remember_event(&mut dirty, "lib".into(), base + Duration::from_secs(2));
        remember_event(&mut dirty, "lib".into(), base + Duration::from_secs(1));
        assert_eq!(dirty["lib"], base + Duration::from_secs(2));
    }
}

pub fn start(app: &AppHandle, lib_id: &str, path: &str) {
    // Never auto-watch network mounts — FSEvents over SMB/NFS fires phantom events
    // that loop the scanner endlessly. Those libraries refresh via manual Reindex.
    if index::is_network_path(std::path::Path::new(path)) {
        return;
    }
    let watchers = app.state::<Watchers>();
    let tx = app.state::<WatchTx>().0.clone();
    let id = lib_id.to_string();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            let _ = tx.send((id.clone(), Instant::now()));
        }
    }) {
        Ok(w) => w,
        Err(_) => return,
    };
    if watcher.watch(std::path::Path::new(path), RecursiveMode::Recursive).is_ok() {
        watchers.0.lock().unwrap().insert(lib_id.to_string(), watcher);
    }
}

pub fn stop(app: &AppHandle, lib_id: &str) {
    if let Some(w) = app.state::<Watchers>().0.lock().unwrap().remove(lib_id) {
        drop(w);
    }
}

/// Start watchers for all libraries currently flagged watch=1 (on boot).
pub fn start_all(app: &AppHandle) {
    let rows: Vec<(String, String)> = {
        let db = app.state::<Db>();
        let conn = match db.0.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut stmt = match conn.prepare("SELECT id, path FROM libraries WHERE watch=1") {
            Ok(s) => s,
            Err(_) => return,
        };
        let mapped = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            .unwrap_or_default();
        mapped
    };
    for (id, path) in rows {
        // Migrate existing network-mounted libraries off watch (they were the
        // source of the endless rescan loop) so the UI reflects reality.
        if index::is_network_path(std::path::Path::new(&path)) {
            eprintln!("[watch] {path}: network mount — auto-watch disabled");
            if let Some(db) = app.try_state::<Db>() {
                if let Ok(c) = db.0.lock() {
                    let _ = c.execute("UPDATE libraries SET watch=0 WHERE id=?1", [&id]);
                }
            }
            continue;
        }
        start(app, &id, &path);
    }
}
