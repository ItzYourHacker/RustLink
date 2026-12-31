use serde_json::{Map, Value, json};

#[derive(Clone, Default)]
pub struct Viewer {
    pub visitor: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Search {
    Sections,
    LastSection { host: &'static str, params: &'static str },
    Music { url: &'static str, params: [&'static str; 4] },
    Nothing,
    Unsupported,
}

pub struct Client {
    pub key: &'static str,
    pub name: &'static str,
    pub label: &'static str,
    pub log: &'static str,
    pub version: &'static str,
    pub agent: &'static str,
    device: &'static [(&'static str, &'static str)],
    pub params: Option<&'static str>,
    pub needs_script: bool,
    pub embedded: bool,
    pub signs_in: bool,
    has_visitor: bool,
    pub search: Search,
    pub music: bool,
    pub reports_playlist_error: bool,
}

const PLAIN: Client = Client {
    key: "",
    name: "",
    label: "",
    log: "",
    version: "",
    agent: "",
    device: &[],
    params: None,
    needs_script: false,
    embedded: false,
    signs_in: false,
    has_visitor: false,
    search: Search::Nothing,
    music: false,
    reports_playlist_error: false,
};

const API: &str = "https://youtubei.googleapis.com";
const SITE: &str = "https://www.youtube.com";
const VIDEOS: &str = "EgIQAQ%3D%3D";

pub const CLIENTS: &[Client] = &[
    Client {
        key: "Android",
        name: "ANDROID",
        label: "YouTube-Android",
        log: "youtube-android",
        version: "20.01.35",
        agent: "com.google.android.youtube/20.01.35 (Linux; U; Android 14) identity",
        device: &[
            ("deviceMake", "Google"),
            ("deviceModel", "Pixel 6"),
            ("osName", "Android"),
            ("osVersion", "14"),
            ("androidSdkVersion", "34"),
        ],
        has_visitor: true,
        search: Search::Sections,
        ..PLAIN
    },
    Client {
        key: "AndroidVR",
        name: "ANDROID_VR",
        label: "YouTube-AndroidVR",
        log: "YouTube-AndroidVR",
        version: "1.65.10",
        agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        device: &[("deviceMake", "Meta"), ("osName", "Android"), ("osVersion", "12L"), ("androidSdkVersion", "32")],
        has_visitor: true,
        search: Search::LastSection { host: API, params: VIDEOS },
        ..PLAIN
    },
    Client {
        key: "IOS",
        name: "IOS",
        label: "youtube-ios",
        log: "youtube-ios",
        version: "21.02.1",
        agent: "com.google.ios.youtube/21.02.1 (iPhone16,2; U; CPU iOS 18_2 like Mac OS X;)",
        device: &[
            ("deviceMake", "Apple"),
            ("deviceModel", "iPhone16,2"),
            ("osName", "iPhone"),
            ("osVersion", "18.2.22C152"),
        ],
        params: Some("2AMB"),
        has_visitor: true,
        search: Search::Unsupported,
        ..PLAIN
    },
    Client {
        key: "Music",
        name: "ANDROID_MUSIC",
        label: "YouTube-Music",
        log: "YouTube-Music",
        version: "8.47.54",
        agent: "com.google.android.apps.youtube.music/8.47.54 (Linux; U; Android 14 gzip)",
        device: &[
            ("deviceMake", "Google"),
            ("deviceModel", "Pixel 6"),
            ("osName", "Android"),
            ("osVersion", "14"),
            ("androidSdkVersion", "30"),
        ],
        search: Search::Music {
            url: "https://music.youtube.com/youtubei/v1/search",
            params: [
                "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D",
                "EgWKAQIoAWoKEAMQBBAJEAoQBRAB",
                "EgWKAQIYAWoKEAMQBBAJEAoQBRAB",
                "EgWKAQIYAWoKEAMQBBAJEAoQBRAB",
            ],
        },
        music: true,
        ..PLAIN
    },
    Client {
        key: "WebRemix",
        name: "WEB_REMIX",
        label: "YouTube-Music",
        log: "YouTube-Music",
        version: "1.20260721.00.00",
        agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) YouTubeMusic/3.12.0 Chrome/148.0.7778.271 Electron/42.5.0 Safari/537.36",
        search: Search::Music {
            url: "https://music.youtube.com/youtubei/v1/search?prettyPrint=false",
            params: [
                "EgWKAQIIAWoQEAQQAxAJEAUQChAQEBUQEQ%3D%3D",
                "EgeKAQQoAEABahAQBBADEAkQBRAKEBAQFRAR",
                "EgWKAQIYAWoQEAQQAxAJEAUQChAQEBUQEQ%3D%3D",
                "EgWKAQIgAWoQEAQQAxAJEAUQChAQEBUQEQ%3D%3D",
            ],
        },
        music: true,
        ..PLAIN
    },
    Client {
        key: "TV",
        name: "TVHTML5",
        label: "YouTube-TV",
        log: "YouTube-TV",
        version: "7.20260708.13.02",
        agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 8.0) Cobalt/Version (unlike Gecko) v8/11.4.233.17-gold Starboard/16, Tizen;Samsung;KantM_2024;8.0/2300.0 (Samsung, QN90D_98, Wired",
        device: &[("browserVersion", "25.lts.40.1035033-gold"), ("browserName", "Cobalt")],
        params: Some("2AMB"),
        needs_script: true,
        signs_in: true,
        ..PLAIN
    },
    Client {
        key: "TV_DOWN",
        name: "TVHTML5",
        label: "YouTube-TV_DOWN",
        log: "YouTube-TV_DOWN_DOWN",
        version: "5.20260713",
        agent: "Mozilla/5.0 (Unknown) Cobalt/5.150.00-qa (unlike Gecko) Starboard/3, Unknown;Unknown;Unknown;0/Unknown (Chromium, Starboard, Wired)",
        device: &[("browserVersion", "5.150.00-qa"), ("browserName", "Cobalt")],
        params: Some("2AMB"),
        needs_script: true,
        signs_in: true,
        ..PLAIN
    },
    Client {
        key: "TVCast",
        name: "TVHTML5_CAST",
        label: "YouTube-TVCast",
        log: "YouTube-TVCast",
        version: "7.20190924",
        agent: "Mozilla/5.0 (Linux; Android) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.0.0 Safari/537.36 CrKey/1.54.248666",
        params: Some("2AMB"),
        needs_script: true,
        has_visitor: true,
        ..PLAIN
    },
    Client {
        key: "Web",
        name: "WEB",
        label: "YouTube-Web",
        log: "youtube-web",
        version: "2.20260706.00.00",
        agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36",
        device: &[("platform", "DESKTOP")],
        needs_script: true,
        search: Search::LastSection { host: SITE, params: VIDEOS },
        reports_playlist_error: true,
        ..PLAIN
    },
    Client {
        key: "WebEmbedded",
        name: "WEB_EMBEDDED_PLAYER",
        label: "YouTube-WebEmbedded",
        log: "youtube-webembedded",
        version: "2.20260630.09.00",
        agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36,gzip(gfe)",
        device: &[("platform", "DESKTOP")],
        params: Some("2AMB"),
        needs_script: true,
        embedded: true,
        has_visitor: true,
        search: Search::LastSection { host: SITE, params: "EgVo2aDSNQ==" },
        reports_playlist_error: true,
        ..PLAIN
    },
    Client {
        key: "VisionOs",
        name: "VISIONOS",
        label: "YouTube-VisionOS",
        log: "YouTube-VisionOS",
        version: "0.1",
        agent: "com.google.ios.youtube/0.1 (RealityDevice14,1; U; CPU visionOS 1_3 like Mac OS X;)",
        device: &[
            ("deviceMake", "Apple"),
            ("deviceModel", "RealityDevice14,1"),
            ("osName", "visionOS"),
            ("osVersion", "1.3.21O771"),
        ],
        params: Some("2AMB"),
        has_visitor: true,
        search: Search::LastSection { host: API, params: VIDEOS },
        ..PLAIN
    },
];

pub fn find(key: &str) -> Option<&'static Client> {
    CLIENTS.iter().find(|client| client.key == key)
}

impl Client {
    pub fn visitor<'a>(&self, viewer: &'a Viewer) -> Option<&'a str> {
        viewer.visitor.as_deref().filter(|visitor| self.has_visitor && !visitor.is_empty())
    }

    pub fn context(&self, viewer: &Viewer) -> Value {
        let mut client = Map::new();
        let mut put = |name: &str, value: Value| client.insert(name.to_owned(), value);
        put("clientName", self.name.into());
        put("clientVersion", self.version.into());
        let before_agent = |name: &str| matches!(name, "browserVersion" | "browserName" | "platform");
        for (name, value) in self.device.iter().filter(|(name, _)| before_agent(name)) {
            put(name, (*value).into());
        }
        put("userAgent", self.agent.into());
        for (name, value) in self.device.iter().filter(|(name, _)| !before_agent(name)) {
            put(name, (*value).into());
        }
        if self.key == "IOS" {
            put("utcOffsetMinutes", 0.into());
        }
        put("hl", "en".into());
        put("gl", "US".into());
        if self.key == "WebRemix" {
            put("applicationState", "ACTIVE".into());
        }
        if self.has_visitor {
            put("visitorData", viewer.visitor.clone().into());
        }
        let mut context = json!({"client": client, "user": {"lockedSafetyMode": false}, "request": {"useSsl": true}});
        if self.embedded {
            context["thirdParty"] = json!({
                "embedUrl": "https://www.google.com/search?q=youtube",
                "embeddedPlayerContext": {"ancestorOrigins": ["https://www.google.com"]}
            });
        }
        context
    }
}
