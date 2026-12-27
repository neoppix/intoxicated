//! The server list, in place of the web page the app shell opens for it.
//!
//! Clicking an experience's servers makes the engine ask for a web view on
//! `https://www.roblox.com/games/servers-section/<universe id>`. This client
//! has no web view, so it opens its own window for that one address:
//! `intoxicated-settings --servers` (settings/src/servers.cpp), which draws
//! and nothing else. This module fetches what it shows and joins what is
//! picked. The two talk in lines of JSON over the window's stdin and stdout;
//! the messages are listed at the top of servers.cpp.
//!
//! **The sign-in stays here.** Requests carry the session cookie the engine
//! already holds, to the hosts in [`API_HOSTS`] and nowhere else; pictures
//! come from Roblox's picture servers without it. Neither the cookie nor a
//! private server's access code is given to the window or printed. An access
//! code is kept by server id and looked up when that server is joined.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{account, cookie_jar, deeplink, net};

/// The only hosts that are asked for anything with the session.
const API_HOSTS: [&str; 3] = ["games.roblox.com", "users.roblox.com", "thumbnails.roblox.com"];
/// Where pictures come from.
const PICTURES: &str = ".rbxcdn.com";
const ANSWER_CAP: u64 = 4 * 1024 * 1024;
const PICTURE_CAP: u64 = 1024 * 1024;
/// Waits before asking again after "Too Many Requests".
const PATIENCE: [u64; 3] = [2, 5, 10];
/// Pictures fetched at the same time.
const AT_ONCE: usize = 8;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The universe id when `url` is the page of an experience's servers.
pub fn universe_of(url: &str) -> Option<u64> {
    let path = url.strip_prefix("https://www.roblox.com/games/servers-section/")?;
    let id = path.split(['?', '#']).next()?.trim_end_matches('/');
    id.parse().ok().filter(|id| *id != 0)
}

struct Place {
    id: u64,
    name: String,
}

struct List {
    window: Mutex<ChildStdin>,
    universe: u64,
    place: Mutex<Option<Arc<Place>>>,
    /// Access codes by private server id.
    codes: Mutex<HashMap<String, String>>,
    /// What Roblox wants back with a change; it says so when it is missing.
    csrf: Mutex<String>,
}

static OPEN: Mutex<Option<Arc<List>>> = Mutex::new(None);

/// The window's program: the one built beside this client, else the installed one.
fn program() -> PathBuf {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.parent()?.join("settings/build/intoxicated-settings")))
        .filter(|p| p.is_file());
    beside.unwrap_or_else(|| "intoxicated-settings".into())
}

/// Open the list for `universe`. `instead` runs when the window ends without
/// having asked for anything, as an older settings app does.
pub fn open(universe: u64, instead: impl FnOnce() + Send + 'static) -> Result<(), String> {
    let mut command = Command::new(program());
    command.arg("--servers");
    match crate::android::assets::fonts_on_disk() {
        Ok(dir) => {
            command.arg("--fonts").arg(dir);
        }
        Err(e) => println!("  servers: Roblox's font is not available ({e}); using the desktop's"),
    }
    if crate::desktop::prefers_dark() {
        command.arg("--dark");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("intoxicated-settings could not be started: {e}"))?;
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("the window has no pipes".into());
    };
    let list = Arc::new(List {
        window: Mutex::new(input),
        universe,
        place: Mutex::new(None),
        codes: Mutex::new(HashMap::new()),
        csrf: Mutex::new(String::new()),
    });
    if let Some(earlier) = lock(&OPEN).replace(list.clone()) {
        earlier.say(json!({"close": true}));
    }
    std::thread::spawn(move || {
        let mut asked = false;
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            asked = true;
            let list = list.clone();
            std::thread::spawn(move || list.answer(&message));
        }
        let _ = child.wait();
        let mut open = lock(&OPEN);
        if open.as_ref().is_some_and(|o| Arc::ptr_eq(o, &list)) {
            *open = None;
        }
        drop(open);
        if !asked {
            println!("  servers: the window did not start; using the browser");
            instead();
        }
    });
    Ok(())
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// `s` for a query value.
fn escape(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
        out
    })
}

fn base64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let n = three.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - three.len()));
        for i in 0..4 {
            out.push(if i <= three.len() { SET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// What Roblox says went wrong, else the status.
fn reason(status: u16, body: &Value) -> String {
    let error = &body["errors"][0];
    let said = [&error["userFacingMessage"], &error["message"]].into_iter().find_map(|m| m.as_str().filter(|m| !m.is_empty()));
    match (status, said) {
        (429, _) => "Roblox is busy. Try again in a moment.".into(),
        (_, Some(said)) => said.chars().take(200).collect(),
        _ => format!("Roblox did not answer (HTTP {status})"),
    }
}

/// One entry of the public or friends list, as the window wants it.
fn server(s: &Value) -> Value {
    let mut faces: Vec<String> = Vec::new();
    for token in s["playerTokens"].as_array().into_iter().flatten() {
        faces.push(format!("t:{}", text(token)));
    }
    if faces.is_empty() {
        for player in s["players"].as_array().into_iter().flatten() {
            faces.push(format!("t:{}", text(&player["playerToken"])));
        }
    }
    faces.truncate(6);
    json!({"id": text(&s["id"]), "playing": s["playing"].as_u64().unwrap_or(0),
           "max": s["maxPlayers"].as_u64().unwrap_or(0), "faces": faces})
}

/// One private server for the window, with its id and access code apart.
fn private(s: &Value, me: i64) -> (Value, String, String) {
    let id = text(&s["vipServerId"]);
    let code = text(&s["accessCode"]);
    let owner = s["owner"]["id"].as_i64().unwrap_or(0);
    let shown = json!({"id": id, "name": text(&s["name"]), "playing": s["playing"].as_u64().unwrap_or(0),
        "max": s["maxPlayers"].as_u64().unwrap_or(0), "faces": [format!("u:{owner}")],
        "canJoin": !code.is_empty(), "mine": owner != 0 && owner == me});
    (shown, id, code)
}

fn person(u: &Value) -> Value {
    let id = text(&u["id"]);
    let name = [&u["displayName"], &u["name"]].into_iter().map(text).find(|n| !n.is_empty()).unwrap_or_default();
    json!({"id": id, "name": name, "face": format!("u:{id}")})
}

/// The body of a change and whether it belongs to the permissions.
fn change(message: &Value) -> Option<(Value, bool)> {
    let ids = |v: &Value| -> Vec<i64> { v.as_array().into_iter().flatten().filter_map(|i| text(i).parse().ok()).collect() };
    let m = |key: &str| message.get(key);
    Some(if let Some(name) = m("name") {
        (json!({"name": name}), false)
    } else if let Some(active) = m("active") {
        (json!({"active": active}), false)
    } else if m("newLink").is_some() {
        (json!({"newJoinCode": true}), false)
    } else if let Some(friends) = m("friends") {
        (json!({"friendsAllowed": friends}), true)
    } else if let Some(add) = m("add") {
        (json!({"usersToAdd": ids(add)}), true)
    } else if let Some(remove) = m("remove") {
        (json!({"usersToRemove": ids(&json!([remove]))}), true)
    } else {
        return None;
    })
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(20)))
            .user_agent(net::user_agent())
            .build()
            .into()
    })
}

/// Refuses every address but the API's, so the session can go nowhere else.
fn api_host(url: &str) -> Result<(), String> {
    let host = net::check(url, None).map_err(|e| e.to_string())?;
    if API_HOSTS.contains(&host.as_str()) { Ok(()) } else { Err(format!("{host} is not asked with a session")) }
}

fn picture(url: &str) -> Option<Vec<u8>> {
    let host = net::check(url, None).ok()?;
    if !host.ends_with(PICTURES) {
        return None;
    }
    let response = agent().get(url).call().ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    let mut bytes = Vec::new();
    response.into_body().into_reader().take(PICTURE_CAP + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= PICTURE_CAP).then_some(bytes)
}

impl List {
    fn say(&self, message: Value) {
        // A window that is gone needs no answer.
        let _ = lock(&self.window).write_all(format!("{message}\n").as_bytes());
    }

    /// One request, with the session when there is one. A `body` is sent with
    /// PATCH, or with POST for the pictures' batch, which changes nothing.
    fn call(&self, url: &str, body: Option<&Value>) -> Result<Value, String> {
        api_host(url)?;
        let session = cookie_jar::session();
        let mut waits = PATIENCE.iter();
        let mut told_csrf = false;
        loop {
            let csrf = lock(&self.csrf).clone();
            let cookie = session.as_ref().map(|s| s.expose().to_string());
            let sent = match body {
                None => {
                    let mut r = agent().get(url);
                    if let Some(c) = &cookie {
                        r = r.header("Cookie", c);
                    }
                    r.call()
                }
                Some(body) => {
                    let batch = url.starts_with("https://thumbnails.");
                    let mut r = if batch { agent().post(url) } else { agent().patch(url) };
                    r = r.header("Content-Type", "application/json");
                    if let Some(c) = &cookie {
                        r = r.header("Cookie", c);
                    }
                    if !csrf.is_empty() {
                        r = r.header("X-CSRF-TOKEN", &csrf);
                    }
                    r.send(body.to_string())
                }
            };
            let response = sent.map_err(|_| "Roblox could not be reached".to_string())?;
            let status = response.status().as_u16();
            if status == 403 && !told_csrf {
                if let Some(token) = response.headers().get("x-csrf-token").and_then(|t| t.to_str().ok()) {
                    *lock(&self.csrf) = token.to_string();
                    told_csrf = true;
                    continue;
                }
            }
            if status == 429 {
                if let Some(wait) = waits.next() {
                    std::thread::sleep(Duration::from_secs(*wait));
                    continue;
                }
            }
            let answer = net::read_capped(response.into_body().into_reader(), ANSWER_CAP, url).unwrap_or_default();
            let answer: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
            if (200..300).contains(&status) {
                return Ok(answer);
            }
            println!("  servers: {} answered HTTP {status}", url.split('?').next().unwrap_or_default());
            return Err(reason(status, &answer));
        }
    }

    fn place(&self) -> Result<Arc<Place>, String> {
        let mut place = lock(&self.place);
        if let Some(place) = place.as_ref() {
            return Ok(place.clone());
        }
        let answer = self.call(&format!("https://games.roblox.com/v1/games?universeIds={}", self.universe), None)?;
        let game = &answer["data"][0];
        let id = game["rootPlaceId"].as_u64().ok_or("Roblox does not know this experience")?;
        Ok(place.insert(Arc::new(Place { id, name: text(&game["name"]) })).clone())
    }

    fn answer(&self, m: &Value) {
        if let Some(what) = m["want"].as_str() {
            match what {
                "private" | "friends" | "public" => {
                    let mut out = self.servers(what, m).unwrap_or_else(|e| json!({"servers": [], "error": e}));
                    out["list"] = json!(what);
                    out["asked"] = m["asked"].clone();
                    self.say(out);
                }
                "settings" => self.settings(&text(&m["id"]), true),
                "people" => self.people(&text(&m["text"])),
                "faces" => self.faces(m["keys"].as_array().map(Vec::as_slice).unwrap_or_default()),
                _ => {}
            }
        } else if let Some(id) = m["change"].as_str() {
            self.change(id, m);
        } else if let Some(id) = m["join"].as_str() {
            self.join("gameInstanceId", id);
        } else if let Some(id) = m["joinPrivate"].as_str() {
            let code = lock(&self.codes).get(id).cloned();
            match code {
                Some(code) => self.join("accessCode", &code),
                None => println!("  servers: that private server cannot be joined"),
            }
        }
    }

    fn servers(&self, which: &str, m: &Value) -> Result<Value, String> {
        let place = self.place()?.id;
        let cursor = escape(&text(&m["cursor"]));
        let base = format!("https://games.roblox.com/v1/games/{place}");
        if which != "public" && cookie_jar::session().is_none() {
            return Err("Sign in to see these servers.".into());
        }
        let url = match which {
            "private" => format!("{base}/private-servers?limit=10&cursor={cursor}"),
            "friends" => format!("{base}/servers/Friend?limit=100&cursor={cursor}"),
            _ => format!(
                "{base}/servers/Public?limit=100&sortOrder={}&excludeFullGames={}&cursor={cursor}",
                if m["ascending"] == true { "Asc" } else { "Desc" },
                m["excludeFull"] == true
            ),
        };
        let answer = self.call(&url, None)?;
        let data = answer["data"].as_array().map(Vec::as_slice).unwrap_or_default();
        let servers: Vec<Value> = if which == "private" {
            let me = account::current_user_id();
            let mut codes = lock(&self.codes);
            data.iter()
                .map(|s| {
                    let (shown, id, code) = private(s, me);
                    if !code.is_empty() {
                        codes.insert(id, code);
                    }
                    shown
                })
                .collect()
        } else {
            data.iter().map(server).collect()
        };
        Ok(json!({"servers": servers, "next": text(&answer["nextPageCursor"])}))
    }

    fn settings(&self, id: &str, icon: bool) {
        let mut out = self.read_settings(id, icon).unwrap_or_else(|e| json!({"error": e}));
        out["settings"] = json!(id);
        self.say(out);
    }

    fn read_settings(&self, id: &str, icon: bool) -> Result<Value, String> {
        let number: u64 = id.parse().map_err(|_| "Not a private server")?;
        let s = self.call(&format!("https://games.roblox.com/v1/vip-servers/{number}"), None)?;
        let place = self.place()?;
        let price = s["subscription"]["price"].as_u64().unwrap_or(0);
        let members: Vec<Value> = s["permissions"]["users"].as_array().into_iter().flatten().map(person).collect();
        let mut out = json!({"name": text(&s["name"]), "experience": place.name,
            "price": if price == 0 { "Free".to_string() } else { format!("{price} Robux") },
            "active": s["active"] == true, "friends": s["permissions"]["friendsAllowed"] == true,
            "members": members, "link": text(&s["link"])});
        if icon {
            let url = format!(
                "https://thumbnails.roblox.com/v1/places/gameicons?placeIds={}&size=256x256&format=Png",
                place.id
            );
            let image = self.call(&url, None).ok().and_then(|a| picture(a["data"][0]["imageUrl"].as_str()?));
            if let Some(image) = image {
                out["icon"] = json!(base64(&image));
            }
        }
        Ok(out)
    }

    fn change(&self, id: &str, m: &Value) {
        let done = id.parse::<u64>().map_err(|_| "Not a private server".to_string()).and_then(|number| {
            let (body, permissions) = change(m).ok_or("Nothing to change")?;
            let tail = if permissions { "/permissions" } else { "" };
            self.call(&format!("https://games.roblox.com/v1/vip-servers/{number}{tail}"), Some(&body))
        });
        match done {
            // What Roblox now has, not what was asked for.
            Ok(_) => self.settings(id, false),
            Err(e) => self.say(json!({"settings": id, "error": e})),
        }
    }

    fn people(&self, name: &str) {
        let found = if name.chars().count() < 3 {
            // Roblox searches from three letters on.
            Ok(Vec::new())
        } else {
            let url = format!("https://users.roblox.com/v1/users/search?limit=10&keyword={}", escape(name));
            self.call(&url, None).map(|a| a["data"].as_array().into_iter().flatten().map(person).collect())
        };
        self.say(match found {
            Ok(found) => json!({"people": name, "found": found}),
            Err(e) => json!({"people": name, "found": [], "error": e}),
        });
    }

    fn faces(&self, keys: &[Value]) {
        for keys in keys.chunks(100) {
            let ask: Vec<Value> = keys
                .iter()
                .filter_map(|key| {
                    let key = key.as_str()?;
                    let mut one = json!({"requestId": key, "type": "AvatarHeadShot", "size": "150x150", "format": "Png"});
                    match key.split_once(':')? {
                        ("t", token) => one["token"] = json!(token),
                        ("u", id) => one["targetId"] = json!(id.parse::<u64>().ok()?),
                        _ => return None,
                    }
                    Some(one)
                })
                .collect();
            if ask.is_empty() {
                continue;
            }
            let Ok(answer) = self.call("https://thumbnails.roblox.com/v1/batch", Some(&json!(ask))) else { continue };
            let ready: Vec<(String, String)> = answer["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((text(&p["requestId"]), p["imageUrl"].as_str().filter(|u| !u.is_empty())?.to_string())))
                .collect();
            let next = Mutex::new(ready.into_iter());
            std::thread::scope(|threads| {
                for _ in 0..AT_ONCE {
                    threads.spawn(|| loop {
                        let Some((key, url)) = lock(&next).next() else { break };
                        if let Some(image) = picture(&url) {
                            self.say(json!({"face": key, "image": base64(&image)}));
                        }
                    });
                }
            });
        }
    }

    fn join(&self, how: &str, value: &str) {
        let joined = self.place().and_then(|place| {
            deeplink::follow(&format!("roblox://experiences/start?placeId={}&{how}={}", place.id, escape(value)))
        });
        match joined {
            Ok(()) => {
                println!("  servers: joining the server that was picked");
                self.say(json!({"close": true}));
            }
            Err(e) => println!("  servers: could not join: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_servers_page_is_taken_over() {
        assert_eq!(universe_of("https://www.roblox.com/games/servers-section/3808081382"), Some(3808081382));
        assert_eq!(universe_of("https://www.roblox.com/games/servers-section/12/?a=b"), Some(12));
        for other in [
            "http://www.roblox.com/games/servers-section/12",
            "https://www.roblox.com.example.com/games/servers-section/12",
            "https://www.roblox.com/games/servers-section/",
            "https://www.roblox.com/games/servers-section/12/edit",
            "https://www.roblox.com/info/terms",
        ] {
            assert_eq!(universe_of(other), None, "{other}");
        }
    }

    #[test]
    fn the_session_goes_to_the_api_and_nowhere_else() {
        assert!(api_host("https://games.roblox.com/v1/games").is_ok());
        for other in ["https://www.roblox.com/", "https://games.roblox.com.example.com/", "http://games.roblox.com/", "https://tr.rbxcdn.com/a"] {
            assert!(api_host(other).is_err(), "{other}");
        }
        assert!(picture("https://example.com/a.png").is_none());
        assert!(picture("https://evilrbxcdn.com/a.png").is_none());
    }

    #[test]
    fn an_access_code_is_not_shown_to_the_window() {
        let s = json!({"vipServerId": 7, "name": "mine", "maxPlayers": 15, "accessCode": "SECRET", "owner": {"id": 5}});
        let (shown, id, code) = private(&s, 5);
        assert_eq!((id.as_str(), code.as_str()), ("7", "SECRET"));
        assert!(!shown.to_string().contains("SECRET"));
        assert_eq!((&shown["mine"], &shown["canJoin"], &shown["faces"][0]), (&json!(true), &json!(true), &json!("u:5")));
        let (other, _, _) = private(&json!({"vipServerId": 8, "owner": {"id": 6}}), 5);
        assert_eq!((&other["mine"], &other["canJoin"]), (&json!(false), &json!(false)));
        assert_eq!(private(&json!({"vipServerId": 8}), 0).0["mine"], json!(false));
    }

    #[test]
    fn changes_name_one_thing() {
        assert_eq!(change(&json!({"change": "1", "name": "x"})), Some((json!({"name": "x"}), false)));
        assert_eq!(change(&json!({"add": ["3", "4"]})), Some((json!({"usersToAdd": [3, 4]}), true)));
        assert_eq!(change(&json!({"remove": "3"})), Some((json!({"usersToRemove": [3]}), true)));
        assert_eq!(change(&json!({"change": "1"})), None);
    }

    #[test]
    fn encodings() {
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg==")] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
        assert_eq!(escape("a b&c=/ü"), "a%20b%26c%3D%2F%C3%BC");
    }

    #[test]
    fn what_roblox_says_is_passed_on() {
        assert_eq!(reason(400, &json!({"errors": [{"message": "No."}]})), "No.");
        assert_eq!(reason(500, &Value::Null), "Roblox did not answer (HTTP 500)");
        assert!(reason(429, &json!({"errors": [{"message": "Too many requests"}]})).contains("busy"));
    }
}
