use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};

use super::{Error, Result, account::AccountInfo};
use crate::{
    sign_in_window::{self, Service, Session as Page, WindowError},
    storage,
};

const SESSION_FILE: &str = "ytmusic-auth.json";
const ORIGIN: &str = "https://music.youtube.com";
const SIGNING_COOKIE: &str = "__Secure-3PAPISID";
const RENEW_PAUSE: Duration = Duration::from_secs(20);

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Profile {
    name: String,
    handle: String,
    picture: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    headers: HashMap<String, String>,
    profile: Profile,
}

impl Stored {
    fn new(cookies: String) -> Self {
        let headers = [("Cookie", cookies.as_str()), ("X-Goog-AuthUser", "0")]
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
        Self {
            headers: headers.into(),
            profile: Profile::default(),
        }
    }

    fn cookies(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .map(|(_, value)| value.as_str())
            .filter(|cookies| cookie(cookies, SIGNING_COOKIE).is_some())
    }

    fn auth_user(&self) -> &str {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-goog-authuser"))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or("0")
    }

    fn info(&self) -> AccountInfo {
        let given = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        AccountInfo {
            name: self.profile.name.clone(),
            handle: given(&self.profile.handle),
            avatar_url: given(&self.profile.picture),
            is_selected: true,
            ..AccountInfo::default()
        }
    }
}

#[derive(Default)]
struct State {
    loaded: bool,
    stored: Option<Stored>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
static RENEWAL: tokio::sync::Mutex<Option<(String, Instant)>> = tokio::sync::Mutex::const_new(None);

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum SignInError {
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error(transparent)]
    Service(#[from] Error),
}

fn path() -> PathBuf {
    storage::data_dir().join(SESSION_FILE)
}

fn read_from(path: &Path) -> Option<Stored> {
    storage::read_private(path).filter(|stored: &Stored| stored.cookies().is_some())
}

fn read_first(paths: &[PathBuf]) -> Option<Stored> {
    paths.iter().find_map(|path| read_from(path))
}

fn with_state<T>(work: impl FnOnce(&mut State) -> T) -> T {
    let mut state = STATE.lock();
    if !state.loaded {
        state.loaded = true;
        state.stored = read_first(&storage::auth_paths(path()));
    }
    work(&mut state)
}

fn write(state: &mut State, stored: Option<Stored>) {
    let written = match &stored {
        Some(stored) => storage::write_private(&path(), stored),
        None => {
            let mut first = Ok(());
            for path in storage::auth_paths(path()) {
                let result = storage::remove_private(&path);
                first = first.and(result);
            }
            first
        }
    };
    if let Err(error) = written {
        log::error!("youtube music session file: {error}");
    }
    state.stored = stored;
}

pub fn cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key.trim().eq_ignore_ascii_case(name) && !value.trim().is_empty()).then(|| value.trim())
    })
}

pub(super) fn sapisid_hash(secret: &str, origin: &str, seconds: u64) -> String {
    let digest = Sha1::digest(format!("{seconds} {secret} {origin}"));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("SAPISIDHASH {seconds}_{hex}")
}

pub(super) fn authorization(cookies: &str) -> Option<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    Some(sapisid_hash(cookie(cookies, SIGNING_COOKIE)?, ORIGIN, now))
}

pub fn is_signed_in() -> bool {
    cookies().is_some()
}

pub(super) fn cookies() -> Option<String> {
    with_state(|state| state.stored.as_ref()?.cookies().map(str::to_owned))
}

pub(super) fn auth_user() -> String {
    with_state(|state| {
        state
            .stored
            .as_ref()
            .map(|stored| stored.auth_user().to_owned())
            .unwrap_or_else(|| "0".into())
    })
}

pub(super) fn known() -> Option<AccountInfo> {
    with_state(|state| Some(state.stored.as_ref()?.info())).filter(|info| !info.name.is_empty())
}

pub(super) fn remember(cookies: &str, info: &AccountInfo) {
    with_state(|state| {
        let Some(mut stored) = state.stored.clone() else {
            return;
        };
        let profile = Profile {
            name: info.name.clone(),
            handle: info.handle.clone().unwrap_or_default(),
            picture: info.avatar_url.clone().unwrap_or_default(),
        };
        if stored.cookies() == Some(cookies) && stored.profile != profile {
            stored.profile = profile;
            write(state, Some(stored));
        }
    });
}

fn from_page(page: Page) -> Result<String> {
    match page {
        Page::YoutubeMusic { cookies } => Ok(cookies),
        Page::SoundCloud { .. } => Err(Error::Parse("a session of another service".into())),
    }
}

pub async fn sign_in(title: String) -> std::result::Result<AccountInfo, SignInError> {
    let cookies = from_page(sign_in_window::ask(Service::YoutubeMusic, &title).await?)?;
    let info = super::account::web::who(&cookies).await?;
    with_state(|state| write(state, Some(Stored::new(cookies.clone()))));
    remember(&cookies, &info);
    Ok(info)
}

pub(super) async fn renew(refused: &str) -> bool {
    let mut last = RENEWAL.lock().await;
    match cookies() {
        None => return false,
        Some(cookies) if cookies != refused => return true,
        Some(_) => {}
    }
    let paused = last
        .as_ref()
        .is_some_and(|(failed, at)| failed == refused && at.elapsed() < RENEW_PAUSE);
    if paused {
        return false;
    }
    let next = async {
        let cookies = from_page(sign_in_window::renew(Service::YoutubeMusic).await?)?;
        let info = super::account::web::who(&cookies).await?;
        Ok::<_, SignInError>((cookies, info))
    }
    .await;
    let (next, info) = match next {
        Ok(next) => next,
        Err(error) => {
            log::warn!("youtube music session was not renewed: {error}");
            *last = Some((refused.to_owned(), Instant::now()));
            return false;
        }
    };
    *last = None;
    let kept = with_state(|state| {
        let current = state.stored.as_ref().and_then(Stored::cookies) == Some(refused);
        if current {
            write(state, Some(Stored::new(next.clone())));
        }
        current
    });
    remember(&next, &info);
    kept
}

pub(super) async fn sign_out() {
    with_state(|state| write(state, None));
    sign_in_window::forget(Service::YoutubeMusic).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_as_the_web_page_does() {
        // sha1("1700000000 invented https://music.youtube.com")
        let header = sapisid_hash("invented", ORIGIN, 1_700_000_000);
        assert_eq!(
            header,
            "SAPISIDHASH 1700000000_9f42ecc863bb6a0baa3a52c30dd1a0ef3b2bbe4b"
        );
        assert_eq!(authorization("SID=1"), None);
        assert!(authorization("SID=1; __Secure-3PAPISID=invented").is_some());
    }

    #[test]
    fn reads_the_file_of_the_old_app() {
        let raw = r#"{
            "headers": { "cookie": "A=1; __Secure-3PAPISID=invented", "X-Goog-AuthUser": "0" },
            "profile": { "name": "Listener", "handle": "", "picture": "https://example.com/a.jpg" }
        }"#;
        let stored: Stored = serde_json::from_str(raw).unwrap();
        assert_eq!(stored.cookies(), Some("A=1; __Secure-3PAPISID=invented"));
        let info = stored.info();
        assert_eq!((info.name.as_str(), info.handle), ("Listener", None));
        let unsigned: Stored =
            serde_json::from_str(r#"{ "headers": { "Cookie": "A=1" } }"#).unwrap();
        assert_eq!(unsigned.cookies(), None);
    }

    #[test]
    fn finds_a_cookie() {
        assert_eq!(cookie("A=1; B=x=y ;C=", "b"), Some("x=y"));
        assert_eq!(cookie("A=1; B=x=y ;C=", "C"), None);
        assert_eq!(cookie("AB=1", "B"), None);
    }

    #[test]
    fn reads_a_legacy_session_when_the_current_one_is_absent() {
        let dir = std::env::temp_dir();
        let current = dir.join(format!(
            "ytmusic-session-current-{}.json",
            std::process::id()
        ));
        let legacy = dir.join(format!(
            "ytmusic-session-legacy-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&current);
        let body = serde_json::json!({ "headers": { "Cookie": "a=b; __Secure-3PAPISID=secret" } });
        std::fs::write(&legacy, body.to_string()).unwrap();
        let stored = read_first(&[current.clone(), legacy.clone()]).unwrap();
        assert_eq!(stored.cookies(), Some("a=b; __Secure-3PAPISID=secret"));
        let unsigned = serde_json::json!({ "headers": { "Cookie": "a=b" } });
        std::fs::write(&current, unsigned.to_string()).unwrap();
        let stored = read_first(&[current.clone(), legacy.clone()]).unwrap();
        assert_eq!(stored.cookies(), Some("a=b; __Secure-3PAPISID=secret"));
        std::fs::remove_file(&current).unwrap();
        std::fs::remove_file(&legacy).unwrap();
    }
}
