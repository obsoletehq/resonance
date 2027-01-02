#[derive(Debug, PartialEq)]
pub struct Profile {
    pub name: &'static str,
    pub version: &'static str,
    pub id: &'static str,
    pub origin: &'static str,
    pub user_agent: Option<&'static str>,
    pub context: &'static [(&'static str, &'static str)],
    pub android_sdk: Option<u32>,
    pub accepts_oauth: bool,
}

const MUSIC: &str = "https://music.youtube.com";
const YOUTUBE: &str = "https://www.youtube.com";

pub static WEB_REMIX: Profile = Profile {
    name: "WEB_REMIX",
    version: "1.20260911.08.00",
    id: "67",
    origin: MUSIC,
    user_agent: None,
    context: &[],
    android_sdk: None,
    accepts_oauth: false,
};

/// youtube.com: channel pages. No authorization.
pub static WEB: Profile = Profile {
    name: "WEB",
    version: "2.20260910.00.00",
    id: "1",
    origin: YOUTUBE,
    user_agent: None,
    context: &[],
    android_sdk: None,
    accepts_oauth: false,
};

pub static TV_ACCOUNT: Profile = Profile {
    name: "TVHTML5",
    version: "7.20260707.07.00",
    id: "7",
    origin: YOUTUBE,
    user_agent: Some(
        "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)",
    ),
    context: &[],
    android_sdk: None,
    accepts_oauth: true,
};
