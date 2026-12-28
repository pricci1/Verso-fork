//! The Settings tab's Catalogs API: read, add and remove OPDS catalogues
//! over Wi-Fi, so readers can paste a server address and login from a phone
//! or computer instead of typing them on e-ink. Writes go through
//! `Store::update_catalogs`, the same serialized write Settings uses, so a
//! removal here prunes the catalogue's download records like one there.
//!
//! A password is write-only, as on the sync tab: responses carry only
//! `has_password`, and a `PUT` without a password keeps the saved one (an
//! empty string is refused, as entering one on the Kindle is). As on the
//! sync tab, a new address for a catalogue with a saved password needs the
//! password again, or anyone who reaches the page could send it to their own
//! server. The address must parse as one on the Kindle (scheme, no spaces);
//! an empty address saves a catalogue at no address, as Settings does while
//! one is drafted.
//!
//! Request headers are edited only here. Their values are write-only like the
//! password: responses carry only the names, a `PUT` without `headers` keeps
//! them, one with `headers` replaces the list (an entry without a `value`
//! keeps the value saved under that name), and a new address needs every
//! value again. [`RESERVED_HEADERS`] are refused.

use std::sync::Arc;

use serde_json::{Value, json};

use super::http::{Body, Response};
use super::upload::{ActivitySink, err, read_json, restart_first};
use super::{Activity, SettingChange};
use crate::i18n::L10n;
use crate::opds::client::is_token_char;
use crate::opds::presets::{PRESETS, complete_address, moves_address, new_catalog_id, preset_name};
use crate::store::{
    Catalog, CatalogHeader, MAX_CATALOG_FIELD_BYTES, MAX_CATALOG_HEADER_VALUE_BYTES, MAX_CATALOG_HEADERS,
    MAX_CATALOG_URL_BYTES, MAX_CATALOGS, Store,
};
use crate::sync::{AddressError, parse_address};

/// The longest body: 50 catalogues at their field limits, as escaped JSON
/// by a client that spells every character long, still fits well inside.
const MAX_BODY: usize = 256 * 1024;

/// Headers Verso and its HTTP client set on catalogue requests (or that shape
/// the connection): one added by the reader would break the request.
const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "authorization",
    "connection",
    "content-length",
    "content-type",
    "expect",
    "host",
    "if-range",
    "keep-alive",
    "range",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
];

/// A header as a `PUT` gives it.
#[derive(serde::Deserialize)]
struct HeaderUpdate {
    name: String,
    value: Option<String>,
}

/// Trims what was typed or pasted and refuses what can't be sent, with the
/// message saying why.
fn check_headers(headers: &mut [HeaderUpdate], l10n: L10n) -> Result<(), String> {
    if headers.len() > MAX_CATALOG_HEADERS {
        return Err(l10n.fmt("catalog-web-headers-too-many", &[("max", MAX_CATALOG_HEADERS.into())]));
    }
    let mut names = std::collections::HashSet::new();
    for header in headers {
        header.name = header.name.trim().to_owned();
        let name = header.name.clone();
        if name.is_empty() || name.len() > MAX_CATALOG_FIELD_BYTES || !name.bytes().all(is_token_char) {
            return Err(l10n.t("catalog-web-header-name").into_owned());
        }
        if RESERVED_HEADERS.iter().any(|r| name.eq_ignore_ascii_case(r)) {
            return Err(l10n.fmt("catalog-web-header-reserved", &[("name", name.into())]));
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(l10n.fmt("catalog-web-header-duplicate", &[("name", name.into())]));
        }
        if let Some(value) = &mut header.value {
            *value = value.trim().to_owned();
            let sendable = value.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b));
            if value.is_empty() || value.len() > MAX_CATALOG_HEADER_VALUE_BYTES || !sendable {
                return Err(header_value_error(&name, l10n));
            }
        }
    }
    Ok(())
}

fn header_value_error(name: &str, l10n: L10n) -> String {
    let args = [("name", name.into()), ("max", MAX_CATALOG_HEADER_VALUE_BYTES.into())];
    l10n.fmt("catalog-web-header-value", &args)
}

pub struct Catalogs {
    store: Store,
    activity: Arc<dyn ActivitySink>,
}

impl Catalogs {
    pub fn new(store: Store, activity: Arc<dyn ActivitySink>) -> Self {
        Self { store, activity }
    }

    /// `GET /api/catalogs`: the list, with `has_password` and the header names
    /// per catalogue and the presets to offer, never a password or a value.
    pub fn get(&self) -> Response {
        Response::json(200, &self.state())
    }

    /// `PUT /api/catalogs`: add a catalogue, or replace the one whose `id`
    /// this names. Without an `id` a fresh one is minted; an `id` no saved
    /// catalogue has is 404, so a stale editor can't resurrect a removed
    /// catalogue under its old id. The name and username are trimmed; the
    /// address is parsed as the Kindle parses one; the preset must be one
    /// of the offered keys (an unknown one is 400, never silently *Other*).
    /// A field given replaces the saved one; a field left out — the
    /// password above all — keeps it, except that a new address for a
    /// catalogue with a saved password or headers is 400 without the password
    /// and every header value. An empty
    /// name, address or username clears that field, as the Kindle's editors
    /// allow while drafting.
    pub fn update(&self, body: &mut Body<'_>) -> Response {
        if self.store.live_data_edited() {
            return Response::json(
                409,
                &json!({
                    "error": restart_first(&self.store),
                    "restart": true,
                }),
            );
        }
        #[derive(serde::Deserialize)]
        struct Update {
            id: Option<String>,
            name: Option<String>,
            url: Option<String>,
            username: Option<String>,
            password: Option<String>,
            preset: Option<String>,
            headers: Option<Vec<HeaderUpdate>>,
        }
        let mut update: Update = match read_json(body, MAX_BODY, "Invalid JSON body.") {
            Ok(update) => update,
            Err(response) => return response,
        };
        let l10n = self.store.l10n();
        if let Some(id) = &update.id
            && (id.len() > MAX_CATALOG_FIELD_BYTES || id.chars().any(char::is_control))
        {
            return err(400, &l10n.t("catalog-web-invalid"));
        }
        let name = update.name.as_deref().map(str::trim);
        if let Some(name) = name
            && (name.len() > MAX_CATALOG_FIELD_BYTES || name.chars().any(char::is_control))
        {
            return err(400, &l10n.t("catalog-web-invalid"));
        }
        let url = match update.url.as_deref().map(parse_address) {
            Some(Ok(url)) if url.len() > MAX_CATALOG_URL_BYTES => {
                return err(400, &l10n.t("sync-web-address-too-long"));
            }
            Some(Ok(url)) => Some(url),
            Some(Err(why)) => return err(400, &l10n.t(address_error(why))),
            None => None,
        };
        let username = update.username.as_deref().map(str::trim);
        if let Some(username) = username
            && (username.len() > MAX_CATALOG_FIELD_BYTES || username.chars().any(char::is_control))
        {
            return err(400, &l10n.t("catalog-web-invalid"));
        }
        let password = match update.password.as_deref() {
            Some("") => return err(400, &l10n.t("sync-web-password-empty")),
            Some(p) if p.len() > MAX_CATALOG_FIELD_BYTES => {
                return err(400, &l10n.t("sync-web-password-too-long"));
            }
            Some(p) => Some(p.to_owned()),
            None => None,
        };
        if let Some(preset) = &update.preset
            && !PRESETS.iter().any(|p| p.key == preset.as_str())
        {
            return err(400, &l10n.t("catalog-web-invalid"));
        }
        if let Some(headers) = &mut update.headers
            && let Err(why) = check_headers(headers, l10n)
        {
            return err(400, &why);
        }

        let mut unknown = false;
        let mut needs_password = false;
        let mut needs_headers = false;
        let mut no_value = None;
        let result = self.store.update_catalogs(|catalogs| {
            let existing = update.id.as_deref().and_then(|id| catalogs.iter().position(|c| c.id == id));
            if update.id.is_some() && existing.is_none() {
                // The closure can't stop the write, so note the miss and
                // leave the list untouched — it rewrites the same bytes —
                // and answer 404 below.
                unknown = true;
                return;
            }
            let preset =
                update.preset.clone().or_else(|| existing.map(|i| catalogs[i].preset.clone())).unwrap_or_default();
            // A different server must not receive the saved password or
            // header values. The closure can't stop the write either, so these
            // too leave the list untouched and answer below.
            let moved = existing
                .zip(url.as_ref())
                .is_some_and(|(index, url)| moves_address(&preset, &catalogs[index].url, url));
            let saved = existing.map(|i| catalogs[i].headers.clone()).unwrap_or_default();
            if moved && password.is_none() && existing.is_some_and(|i| !catalogs[i].password.is_empty()) {
                needs_password = true;
                return;
            }
            let keeps_a_value = match &update.headers {
                Some(headers) => headers.iter().any(|h| h.value.is_none()),
                None => !saved.is_empty(),
            };
            if moved && keeps_a_value {
                needs_headers = true;
                return;
            }
            let mut headers = None;
            if let Some(given) = &update.headers {
                let mut list = Vec::new();
                for header in given {
                    let kept = || saved.iter().find(|h| h.name.eq_ignore_ascii_case(&header.name));
                    let Some(value) = header.value.clone().or_else(|| kept().map(|h| h.value.clone())) else {
                        no_value = Some(header.name.clone());
                        return;
                    };
                    list.push(CatalogHeader { name: header.name.clone(), value });
                }
                headers = Some(list);
            }
            let catalog = match existing {
                Some(index) => &mut catalogs[index],
                None => {
                    catalogs.push(Catalog { id: new_catalog_id(), ..Catalog::default() });
                    catalogs.last_mut().unwrap()
                }
            };
            if let Some(name) = name {
                catalog.name = name.to_owned();
            }
            if let Some(url) = &url {
                catalog.url = url.clone();
            }
            if let Some(username) = username {
                catalog.username = username.to_owned();
            }
            if let Some(password) = &password {
                catalog.password = password.clone();
            }
            if let Some(headers) = headers {
                catalog.headers = headers;
            }
            catalog.url = complete_address(&preset, &catalog.url);
            catalog.preset = preset;
        });
        if unknown {
            return err(404, &l10n.t("catalog-web-not-found"));
        }
        if needs_password {
            return err(400, &l10n.t("sync-web-address-needs-password"));
        }
        if needs_headers {
            return err(400, &l10n.t("catalog-web-address-needs-headers"));
        }
        if let Some(name) = no_value {
            return err(400, &header_value_error(&name, l10n));
        }
        if let Err(e) = result {
            // The store refuses without naming a field: the limits were
            // checked above, so this is the save itself (a newer format's
            // file, a full disk) — nothing was written.
            log::error!("web app: saving a catalogue: {e:#}");
            return err(500, &l10n.t("catalog-web-save-failed"));
        }
        // Never the address or the login: reports would have to redact them.
        log::info!("web app: updated a catalogue");
        self.activity.push(Activity::Setting(SettingChange::Catalogs));
        Response::json(200, &self.state())
    }

    /// `DELETE /api/catalogs?id=…`: the catalogue, through the same write
    /// Settings removes with, so its download records are pruned there too.
    /// An unknown id is 404.
    pub fn delete(&self, id: &str) -> Response {
        if self.store.live_data_edited() {
            return Response::json(
                409,
                &json!({
                    "error": restart_first(&self.store),
                    "restart": true,
                }),
            );
        }
        if id.is_empty() || id.len() > MAX_CATALOG_FIELD_BYTES || id.chars().any(char::is_control) {
            return err(400, &self.store.l10n().t("catalog-web-invalid"));
        }
        let l10n = self.store.l10n();
        let mut removed = false;
        let result = self.store.update_catalogs(|catalogs| {
            let before = catalogs.len();
            catalogs.retain(|c| c.id != id);
            removed = catalogs.len() != before;
        });
        if let Err(e) = result {
            log::error!("web app: removing a catalogue: {e:#}");
            return err(500, &l10n.t("catalog-web-save-failed"));
        }
        if !removed {
            return err(404, &l10n.t("catalog-web-not-found"));
        }
        log::info!("web app: removed a catalogue");
        self.activity.push(Activity::Setting(SettingChange::Catalogs));
        Response::json(200, &self.state())
    }

    fn state(&self) -> Value {
        let l10n = self.store.l10n();
        let catalogs: Vec<Value> = self
            .store
            .catalogs()
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "url": c.url,
                    "username": c.username,
                    "has_password": !c.password.is_empty(),
                    "preset": c.preset,
                    "headers": c.headers.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(),
                })
            })
            .collect();
        let presets: Vec<Value> = PRESETS
            .iter()
            .map(|p| {
                json!({
                    "key": p.key,
                    "name": preset_name(p.key, l10n),
                    "pattern": p.pattern,
                    "placeholder": p.placeholder
                })
            })
            .collect();
        json!({
            "catalogs": catalogs,
            "presets": presets,
            "max": MAX_CATALOGS,
            "max_headers": MAX_CATALOG_HEADERS,
            "restart": self.store.live_data_edited(),
        })
    }
}

/// The message the web app shows for a refused address. Not a `web-`
/// message: those go into the page, which must name no `http://`.
fn address_error(why: AddressError) -> &'static str {
    match why {
        AddressError::Spaces => "sync-web-address-spaces",
        AddressError::Scheme => "sync-web-address-scheme",
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::transfer::api::{Api, Context};
    use crate::transfer::auth::Auth;
    use crate::transfer::progress_sync::ProgressSync;
    use crate::transfer::server::{Server, Timeouts};
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::time::Duration;

    /// A web app with the Settings tab's Catalogs handler (and Sync's, for
    /// the shared recorded activity), signed in.
    pub(super) struct Env {
        // Held so the store's directory outlives the tests.
        _dir: tempfile::TempDir,
        pub store: Store,
        server: Server,
        cookie: String,
        pub activity: Arc<crate::transfer::translate::tests::Recorded>,
    }

    impl Env {
        pub(super) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::at(dir.path().join("data"));
            let activity = Arc::new(crate::transfer::translate::tests::Recorded::default());
            let catalogs = Catalogs::new(store.clone(), activity.clone());
            let progress_sync = ProgressSync::new(store.clone(), activity.clone());
            let api = Arc::new(Api::new(
                Auth::with_code("4827".into()),
                Context {
                    port: 80,
                    names: Box::new(|| vec!["verso.local".into()]),
                    status: Box::new(|| json!({})),
                    changed: Box::new(|| {}),
                    books: None,
                    dictionaries: None,
                    files: None,
                    translate: None,
                    screenshots: None,
                    progress_sync: Some(progress_sync),
                    catalogs: Some(catalogs),
                },
            ));
            let server = Server::start("127.0.0.1:0".parse().unwrap(), api, Timeouts::default()).unwrap();
            let mut env = Self { _dir: dir, store, server, cookie: String::new(), activity };
            let (status, head, _) = env
                .raw("POST /api/login HTTP/1.1\r\nHost: verso.local\r\nX-Verso-Request: 1\r\n", r#"{"code":"4827"}"#);
            assert_eq!(status, 200);
            env.cookie =
                head.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap().into();
            env
        }

        fn raw(&self, head: &str, body: &str) -> (u16, String, String) {
            let mut stream = TcpStream::connect(self.server.addr()).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!("{head}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            let (h, b) = resp.split_once("\r\n\r\n").unwrap();
            (h[9..12].parse().unwrap(), h.to_owned(), b.to_owned())
        }

        pub(super) fn get(&self, path: &str) -> (u16, Value) {
            let head = format!("GET {path} HTTP/1.1\r\nHost: verso.local\r\nCookie: {}\r\n", self.cookie);
            let (code, _, body) = self.raw(&head, "");
            (code, serde_json::from_str(&body).unwrap())
        }

        pub(super) fn put(&self, path: &str, payload: Value) -> (u16, Value) {
            let head = format!(
                "PUT {path} HTTP/1.1\r\nHost: verso.local\r\nCookie: {}\r\nX-Verso-Request: 1\r\n",
                self.cookie
            );
            let (code, _, body) = self.raw(&head, &payload.to_string());
            (code, serde_json::from_str(&body).unwrap())
        }

        pub(super) fn put_raw(&self, path: &str, body: &str) -> (u16, Value) {
            let head = format!(
                "PUT {path} HTTP/1.1\r\nHost: verso.local\r\nCookie: {}\r\nX-Verso-Request: 1\r\n",
                self.cookie
            );
            let (code, _, body) = self.raw(&head, body);
            (code, serde_json::from_str(&body).unwrap_or(Value::Null))
        }

        pub(super) fn delete(&self, path: &str) -> (u16, Value) {
            let head = format!(
                "DELETE {path} HTTP/1.1\r\nHost: verso.local\r\nCookie: {}\r\nX-Verso-Request: 1\r\n",
                self.cookie
            );
            let (code, _, body) = self.raw(&head, "");
            (code, serde_json::from_str(&body).unwrap())
        }
    }

    fn catalog(id: &str, name: &str, url: &str, preset: &str) -> Catalog {
        Catalog {
            id: id.into(),
            name: name.into(),
            url: url.into(),
            username: "reader".into(),
            password: "hunter2".into(),
            preset: preset.into(),
            headers: Vec::new(),
        }
    }

    #[test]
    fn round_trips_with_a_write_only_password_and_a_broken_body_changes_nothing() {
        let env = Env::new();
        let (code, body) = env.get("/api/catalogs");
        assert_eq!(code, 200);
        assert_eq!(body["catalogs"], json!([]));
        assert_eq!(body["max"], MAX_CATALOGS);
        assert_eq!(body["restart"], false);
        assert_eq!(body["presets"].as_array().unwrap().len(), PRESETS.len());
        assert_eq!(body["presets"][0]["key"], "calibre");
        assert_eq!(body["presets"][0]["name"], "Calibre");
        assert_eq!(body["presets"][0]["pattern"], "http://");
        assert_eq!(body["presets"][0]["placeholder"], "http://<computer>:8080/opds");
        assert_eq!(body["presets"][5]["pattern"], "https://www.gutenberg.org/ebooks/search.opds/");
        assert_eq!(body["presets"][7]["name"], "Other");

        // Add one: the password goes in, and never comes back out.
        let (code, body) = env.put(
            "/api/catalogs",
            json!({
                "name": " Home ", "url": " http://192.168.1.50:8080/opds\n",
                "username": " reader ", "password": "hunter2", "preset": "calibre"
            }),
        );
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["catalogs"].as_array().unwrap().len(), 1);
        let saved = &body["catalogs"][0];
        assert_eq!(saved["name"], "Home");
        assert_eq!(saved["url"], "http://192.168.1.50:8080/opds");
        assert_eq!(saved["username"], "reader");
        assert_eq!(saved["has_password"], true);
        assert_eq!(saved["preset"], "calibre");
        assert!(!body.to_string().contains("hunter2"), "{body}");
        let id = saved["id"].as_str().unwrap().to_owned();
        assert!(!id.is_empty());
        assert_eq!(env.store.catalogs(), [catalog(&id, "Home", "http://192.168.1.50:8080/opds", "calibre")]);
        assert!(!env.activity.0.lock().unwrap().is_empty());

        // A PUT without a password keeps the saved one; so does one that
        // only renames.
        let (code, body) = env.put("/api/catalogs", json!({ "id": id, "name": "Work" }));
        assert_eq!(code, 200);
        assert_eq!(body["catalogs"][0]["has_password"], true);
        assert_eq!(env.store.catalogs()[0].password, "hunter2");
        assert_eq!(env.store.catalogs()[0].name, "Work");

        // A new address needs the password again, so the saved one can't be
        // sent to another server; with it, the address changes.
        let before = env.store.catalogs();
        let moved = json!({ "id": id, "url": "http://attacker.lan/opds" });
        assert_eq!(env.put("/api/catalogs", moved).0, 400);
        assert_eq!(env.store.catalogs(), before);
        let moved = json!({ "id": id, "url": "http://192.168.1.51/opds", "password": "hunter3" });
        assert_eq!(env.put("/api/catalogs", moved).0, 200);
        assert_eq!(env.store.catalogs()[0].password, "hunter3");
        for same in ["http://192.168.1.51/opds", "http://192.168.1.51"] {
            let same = json!({ "id": id, "url": same, "name": "Work" });
            assert_eq!(env.put("/api/catalogs", same).0, 200, "an unchanged address needs no password");
            assert_eq!(env.store.catalogs()[0].url, "http://192.168.1.51/opds", "Calibre's path is added");
        }

        // A broken body changes nothing — not even the counter.
        let saves = env.store.catalog_saves();
        let before = env.store.catalogs();
        assert_eq!(env.put_raw("/api/catalogs", "{not json").0, 400);
        assert_eq!(env.store.catalogs(), before);
        assert_eq!(env.store.catalog_saves(), saves);

        // Bad addresses and an empty password are refused, changing nothing.
        for bad in ["192.168.1.50/opds", "http://", "https://a b", "http://x\r\nX: 1"] {
            assert_eq!(env.put("/api/catalogs", json!({ "url": bad })).0, 400, "{bad}");
        }
        assert_eq!(env.put("/api/catalogs", json!({ "password": "" })).0, 400);
        assert_eq!(env.put("/api/catalogs", json!({ "username": "a\nb" })).0, 400);
        assert_eq!(env.put("/api/catalogs", json!({ "preset": "bogus" })).0, 400);
        assert_eq!(env.store.catalogs(), before);

        // An unknown id is 404, never a resurrection.
        assert_eq!(env.put("/api/catalogs", json!({ "id": "gone", "name": "Ghost" })).0, 404);
        assert_eq!(env.store.catalogs(), before);
        assert_eq!(env.delete("/api/catalogs?id=gone").0, 404);
        assert_eq!(env.delete("/api/catalogs").0, 400);

        // Delete removes it, through the one write.
        let (code, body) = env.delete(&format!("/api/catalogs?id={id}"));
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["catalogs"], json!([]));
        assert!(env.store.catalogs().is_empty());
        assert_eq!(env.delete(&format!("/api/catalogs?id={id}")).0, 404, "already gone");
    }

    #[test]
    fn header_values_are_write_only_and_a_new_address_needs_them_again() {
        let env = Env::new();
        let url = "https://books.example.com/opds";
        let (code, body) = env.put(
            "/api/catalogs",
            json!({ "url": url, "headers": [
                { "name": " CF-Access-Client-Id ", "value": " id.access\n" },
                { "name": "CF-Access-Client-Secret", "value": "s3cret" }
            ] }),
        );
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["catalogs"][0]["headers"], json!(["CF-Access-Client-Id", "CF-Access-Client-Secret"]));
        assert_eq!(body["max_headers"], MAX_CATALOG_HEADERS);
        assert!(!body.to_string().contains("s3cret") && !body.to_string().contains("id.access"), "{body}");
        let id = body["catalogs"][0]["id"].clone();
        let header = |name: &str, value: &str| CatalogHeader { name: name.into(), value: value.into() };
        let saved = [header("CF-Access-Client-Id", "id.access"), header("CF-Access-Client-Secret", "s3cret")];
        assert_eq!(env.store.catalogs()[0].headers, saved);

        // Left out, or listed without values, they stay; a new value replaces
        // one and a name left out of the list is removed.
        assert_eq!(env.put("/api/catalogs", json!({ "id": id, "name": "Home" })).0, 200);
        assert_eq!(env.store.catalogs()[0].headers, saved);
        let rotate = json!({ "id": id, "headers": [
            { "name": "cf-access-client-id" },
            { "name": "CF-Access-Client-Secret", "value": "rotated" }
        ] });
        assert_eq!(env.put("/api/catalogs", rotate).0, 200);
        assert_eq!(env.store.catalogs()[0].headers[0], header("cf-access-client-id", "id.access"));
        assert_eq!(env.store.catalogs()[0].headers[1].value, "rotated");

        // Another address gets no saved value: not by leaving the headers out,
        // nor by naming one of them.
        let before = env.store.catalogs();
        let elsewhere = "https://elsewhere.example.com/opds";
        for headers in [None, Some(json!([{ "name": "cf-access-client-id" }]))] {
            let mut payload = json!({ "id": id, "url": elsewhere });
            if let Some(headers) = headers {
                payload["headers"] = headers;
            }
            let (code, body) = env.put("/api/catalogs", payload);
            assert_eq!(code, 400, "{body}");
            assert_eq!(body["error"], "For a new address, enter the header values again.");
        }
        assert_eq!(env.store.catalogs(), before);

        // Headers Verso sets, names that aren't names, repeats, values that
        // can't be sent and too many are refused, changing nothing.
        let nine: Vec<Value> =
            (0..=MAX_CATALOG_HEADERS).map(|i| json!({ "name": format!("X-{i}"), "value": "v" })).collect();
        let long = "v".repeat(MAX_CATALOG_HEADER_VALUE_BYTES + 1);
        for headers in [
            json!([{ "name": "authorization", "value": "Bearer x" }]),
            json!([{ "name": "Host", "value": "h" }]),
            json!([{ "name": "Range", "value": "bytes=0-" }]),
            json!([{ "name": "", "value": "v" }]),
            json!([{ "name": "X Key", "value": "v" }]),
            json!([{ "name": "X-Key:", "value": "v" }]),
            json!([{ "name": "X-Key", "value": "v" }, { "name": "x-key", "value": "w" }]),
            json!([{ "name": "X-Key", "value": "" }]),
            json!([{ "name": "X-Key", "value": "two\nlines" }]),
            json!([{ "name": "X-Key", "value": "café" }]),
            json!([{ "name": "X-Key", "value": long }]),
            json!([{ "name": "X-New" }]),
            json!(nine),
        ] {
            let (code, body) = env.put("/api/catalogs", json!({ "id": id, "headers": headers }));
            assert_eq!(code, 400, "{headers}: {body}");
        }
        assert_eq!(env.store.catalogs(), before);

        // With every value the address moves; an empty list removes them all.
        let moved = json!({ "id": id, "url": elsewhere, "headers": [{ "name": "X-Key", "value": "new" }] });
        assert_eq!(env.put("/api/catalogs", moved).0, 200);
        assert_eq!(env.store.catalogs()[0].headers, [header("X-Key", "new")]);
        assert_eq!(env.put("/api/catalogs", json!({ "id": id, "headers": [] })).0, 200);
        assert!(env.store.catalogs()[0].headers.is_empty());
    }

    #[test]
    fn field_limits_hold_and_live_data_edits_lock_writes_with_409() {
        let env = Env::new();
        // Each field at its limit saves; one byte over is refused and
        // writes nothing.
        let (code, _) = env.put(
            "/api/catalogs",
            json!({
                "name": "n".repeat(MAX_CATALOG_FIELD_BYTES),
                "url": format!("http://{}", "h".repeat(MAX_CATALOG_URL_BYTES - 7)),
                "username": "u".repeat(MAX_CATALOG_FIELD_BYTES),
                "password": "p".repeat(MAX_CATALOG_FIELD_BYTES),
                "preset": "cops"
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(env.store.catalogs().len(), 1);
        let before = env.store.catalogs();
        for payload in [
            json!({ "name": "n".repeat(MAX_CATALOG_FIELD_BYTES + 1) }),
            json!({ "url": format!("http://{}", "h".repeat(MAX_CATALOG_URL_BYTES - 6)) }),
            json!({ "username": "u".repeat(MAX_CATALOG_FIELD_BYTES + 1) }),
            json!({ "password": "p".repeat(MAX_CATALOG_FIELD_BYTES + 1) }),
            json!({ "id": "i".repeat(MAX_CATALOG_FIELD_BYTES + 1) }),
            json!({ "name": "é".repeat(MAX_CATALOG_FIELD_BYTES / 2 + 1) }),
        ] {
            assert_eq!(env.put("/api/catalogs", payload).0, 400);
        }
        assert_eq!(env.store.catalogs(), before);

        // The count limit: the 51st is refused by the store itself.
        let env = Env::new();
        env.store
            .update_catalogs(|catalogs| {
                catalogs.extend((0..MAX_CATALOGS).map(|i| catalog(&format!("c{i}"), "N", "http://h/opds", "")))
            })
            .unwrap();
        let (code, body) = env.put("/api/catalogs", json!({ "name": "One too many" }));
        assert_eq!(code, 500, "{body}");
        assert_eq!(env.store.catalogs().len(), MAX_CATALOGS);

        // Live-data edits lock every write with 409; reads still answer.
        env.store.note_live_data_edit();
        assert_eq!(env.put("/api/catalogs", json!({ "id": "c0", "name": "Nope" })).0, 409);
        assert_eq!(env.delete("/api/catalogs?id=c0").0, 409);
        let (code, body) = env.get("/api/catalogs");
        assert_eq!(code, 200);
        assert_eq!(body["restart"], true);
        assert_eq!(env.store.catalogs().len(), MAX_CATALOGS);
    }
}
