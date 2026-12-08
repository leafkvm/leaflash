//! The LeafKVM prod server: which firmware a board may install, and the
//! signed download link, which the server hands out only to a genuine
//! board.
//!
//! The link is a challenge round trip: leaflash asks for a challenge naming
//! the update; the server encrypts a random 32-byte nonce with the key it
//! recorded for the board and files the request under it; the board's
//! loader encrypts the nonce with the key in its OTP (custom commands 0xC0,
//! 0xC1; the key never leaves the SoC); leaflash hands that back and gets
//! the link and the image's BLAKE3. Without the board there is no link.
//!
//! The wire types mirror the server's (`check-update`, `create-challenge`,
//! `resolve-challenge`); the variant (se/ne) is the server's choice.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::board::{Loader, Vendor};

pub const DEFAULT_SERVER: &str = "https://leafkvm-api.t123yh.xyz/api/";
/// The channel a board's own updates follow.
pub const DEFAULT_CHANNEL: &str = "stable";
pub const DEFAULT_TYPE: &str = "erofs";

const NONCE_LEN: usize = 32;

/// One firmware image the server offers a board.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UpdateInfo {
    /// What the download is asked for by, e.g. `37.erofs`.
    pub id: String,
    pub version: i64,
    #[serde(default)]
    pub typ: Option<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(default)]
    pub time: Option<String>,
}

/// A signed, time-limited link to an image, and its BLAKE3.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DownloadUrl {
    pub url: String,
    pub hash: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CheckUpdate {
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_newer_than: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_all: Option<bool>,
}

/// The server's API, so the flows can run against a fake.
pub trait ProdApi {
    fn check_update(&self, req: &CheckUpdate) -> Result<Vec<UpdateInfo>>;
    /// Ask for a challenge for the download of `update_id`; returns the nonce.
    fn create_challenge(&self, device_id: &str, update_id: &str) -> Result<[u8; NONCE_LEN]>;
    fn resolve_challenge(&self, encrypted: &[u8; NONCE_LEN]) -> Result<DownloadUrl>;
    /// Where it is, for messages.
    fn base(&self) -> &str;
}

/// The real server, over HTTPS.
pub struct HttpProd {
    base: String,
    agent: ureq::Agent,
}

impl HttpProd {
    pub fn new(base: &str) -> HttpProd {
        let mut base = base.trim().to_string();
        if !base.ends_with('/') {
            base.push('/');
        }
        crate::download::tls_init();
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(concat!("leaflash/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        HttpProd { base, agent }
    }

    fn post<Req: Serialize, Resp: DeserializeOwned>(&self, api: &str, req: &Req) -> Result<Resp> {
        let url = format!("{}{api}", self.base);
        let body = serde_json::to_string(req)?;
        let mut resp = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|e| anyhow!("cannot reach {url}: {e}"))?;
        let status = resp.status();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| anyhow!("{url} gave an unreadable answer: {e}"))?;
        if !status.is_success() {
            let detail = text.trim();
            bail!(
                "the server answered {status}{}{detail}",
                if detail.is_empty() { "" } else { ": " }
            );
        }
        serde_json::from_str(&text).with_context(|| format!("unparsable answer from {url}"))
    }
}

#[derive(Serialize)]
enum ChallengeContent<'a> {
    GetFirmwareDownloadUrl { update_id: &'a str },
}

#[derive(Serialize)]
struct CreateChallenge<'a> {
    content: ChallengeContent<'a>,
    device_id: &'a str,
}

#[derive(Deserialize)]
struct Nonce {
    nonce: String,
}

#[derive(Serialize)]
struct ResolveChallenge {
    encrypted_nonce: String,
}

#[derive(Deserialize)]
struct Versions {
    versions: Vec<UpdateInfo>,
}

impl ProdApi for HttpProd {
    fn check_update(&self, req: &CheckUpdate) -> Result<Vec<UpdateInfo>> {
        let resp: Versions = self.post("check-update", req)?;
        Ok(resp.versions)
    }

    fn create_challenge(&self, device_id: &str, update_id: &str) -> Result<[u8; NONCE_LEN]> {
        let resp: Nonce = self.post(
            "create-challenge",
            &CreateChallenge {
                content: ChallengeContent::GetFirmwareDownloadUrl { update_id },
                device_id,
            },
        )?;
        let bytes = hex::decode(resp.nonce.trim()).context("the server's nonce is not hex")?;
        bytes
            .try_into()
            .map_err(|_| anyhow!("the server's nonce is not {NONCE_LEN} bytes"))
    }

    fn resolve_challenge(&self, encrypted: &[u8; NONCE_LEN]) -> Result<DownloadUrl> {
        self.post(
            "resolve-challenge",
            &ResolveChallenge {
                encrypted_nonce: hex::encode(encrypted),
            },
        )
    }

    fn base(&self) -> &str {
        &self.base
    }
}

/// Which release to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    Channel(String),
    Version(i64),
}

/// The release the server offers `device_id` for `want`.
pub fn find_release(
    api: &dyn ProdApi,
    device_id: &str,
    want: &Want,
    typ: &str,
) -> Result<UpdateInfo> {
    let req = match want {
        Want::Channel(c) => CheckUpdate {
            device_id: device_id.to_string(),
            channel: Some(c.clone()),
            typ: Some(typ.to_string()),
            ..Default::default()
        },
        Want::Version(_) => CheckUpdate {
            device_id: device_id.to_string(),
            typ: Some(typ.to_string()),
            show_all: Some(true),
            ..Default::default()
        },
    };
    let versions = api.check_update(&req).with_context(|| {
        format!(
            "asking {} for firmware for device {device_id} (is the board registered?)",
            api.base()
        )
    })?;
    let found = match want {
        Want::Channel(_) => versions.into_iter().next(),
        Want::Version(v) => versions.into_iter().find(|u| u.version == *v),
    };
    found.ok_or_else(|| match want {
        Want::Channel(c) => {
            anyhow!("the server has no {typ} firmware on the {c} channel for this board")
        }
        Want::Version(v) => anyhow!("the server has no {typ} firmware version {v} for this board"),
    })
}

/// The board's answer to a challenge: its loader encrypts the nonce with
/// the device key.
pub fn answer_challenge(
    loader: &mut dyn Loader,
    nonce: &[u8; NONCE_LEN],
) -> Result<[u8; NONCE_LEN]> {
    loader
        .vendor_out(Vendor::OemCipher, 0, nonce)
        .context("handing the challenge to the board")?;
    let mut answer = [0u8; NONCE_LEN];
    loader
        .vendor_in(Vendor::OemResult, 0, &mut answer)
        .context("reading the board's answer to the challenge")?;
    Ok(answer)
}

/// The download link for `update`, through the board's challenge answer.
pub fn download_url(
    api: &dyn ProdApi,
    loader: &mut dyn Loader,
    device_id: &str,
    update: &UpdateInfo,
) -> Result<DownloadUrl> {
    let nonce = api
        .create_challenge(device_id, &update.id)
        .context("the server would not issue a challenge")?;
    let answer = answer_challenge(loader, &nonce)?;
    let url = api.resolve_challenge(&answer).context(
        "the server did not accept the board's answer (is this the board the server knows?)",
    )?;
    if url.hash.len() != 64 || !url.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the server's BLAKE3 for {} is not 64 hex digits", update.id);
    }
    Ok(DownloadUrl {
        url: url.url,
        hash: url.hash.to_ascii_lowercase(),
    })
}

/// The variant (`se`, `ne`) a download link's path names, if it does
/// (`.../0-2/se/37.erofs?...`).
pub fn variant_of_url(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let mut parts = path.rsplit('/');
    parts.next()?;
    let v = parts.next()?;
    (v.len() == 2 && v.bytes().all(|b| b.is_ascii_lowercase())).then(|| v.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A server that knows one board (its key) and two releases.
    pub(crate) struct FakeProd {
        pub key: [u8; 32],
        pub device_id: String,
        pub hash: String,
        pub url: String,
        pub nonce: RefCell<Option<[u8; 32]>>,
        pub requests: RefCell<Vec<String>>,
    }

    impl FakeProd {
        pub(crate) fn new(key: [u8; 32], device_id: &str, hash: &str) -> FakeProd {
            FakeProd {
                key,
                device_id: device_id.into(),
                hash: hash.into(),
                url: "https://cdn.invalid/firmware/0-2/se/37.erofs?sig=x".into(),
                nonce: RefCell::new(None),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl ProdApi for FakeProd {
        fn check_update(&self, req: &CheckUpdate) -> Result<Vec<UpdateInfo>> {
            self.requests
                .borrow_mut()
                .push(format!("check-update {}", serde_json::to_string(req)?));
            if req.device_id != self.device_id {
                bail!("the server answered 404 Not Found: unknown device");
            }
            let all = vec![
                UpdateInfo {
                    id: "38.erofs".into(),
                    version: 38,
                    typ: Some("erofs".into()),
                    channels: vec![],
                    time: None,
                },
                UpdateInfo {
                    id: "37.erofs".into(),
                    version: 37,
                    typ: Some("erofs".into()),
                    channels: vec!["stable".into(), "testing".into()],
                    time: None,
                },
            ];
            Ok(match (&req.channel, req.show_all) {
                (Some(c), _) => all
                    .into_iter()
                    .filter(|u| u.channels.contains(c))
                    .take(1)
                    .collect(),
                (None, Some(true)) => all,
                (None, _) => all.into_iter().take(1).collect(),
            })
        }

        fn create_challenge(&self, device_id: &str, update_id: &str) -> Result<[u8; 32]> {
            self.requests
                .borrow_mut()
                .push(format!("create-challenge {device_id} {update_id}"));
            let nonce: [u8; 32] = std::array::from_fn(|i| i as u8 * 3);
            *self.nonce.borrow_mut() = Some(nonce);
            Ok(nonce)
        }

        fn resolve_challenge(&self, encrypted: &[u8; 32]) -> Result<DownloadUrl> {
            self.requests.borrow_mut().push("resolve-challenge".into());
            let nonce = self
                .nonce
                .borrow_mut()
                .take()
                .ok_or(anyhow!("no challenge"))?;
            if crate::fake::World::cipher(&self.key, &nonce) != *encrypted {
                bail!("the server answered 403 Forbidden: bad answer");
            }
            Ok(DownloadUrl {
                url: self.url.clone(),
                hash: self.hash.clone(),
            })
        }

        fn base(&self) -> &str {
            "fake://prod/"
        }
    }

    #[test]
    fn wire_format() {
        let req = CheckUpdate {
            device_id: "ab".into(),
            channel: Some("stable".into()),
            typ: Some("erofs".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"device_id":"ab","channel":"stable","typ":"erofs"}"#
        );
        let c = CreateChallenge {
            content: ChallengeContent::GetFirmwareDownloadUrl {
                update_id: "37.erofs",
            },
            device_id: "ab",
        };
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"content":{"GetFirmwareDownloadUrl":{"update_id":"37.erofs"}},"device_id":"ab"}"#
        );
        let v: Versions = serde_json::from_str(
            r#"{"versions":[{"id":"37.erofs","name":null,"version":37,"time":"2026-11-26T19:33:00Z","typ":"erofs","channels":["stable","testing"]}]}"#,
        )
        .unwrap();
        assert_eq!(v.versions[0].version, 37);
        assert_eq!(v.versions[0].channels, ["stable", "testing"]);
    }

    #[test]
    fn releases() {
        let api = FakeProd::new([1; 32], "dev", &"a".repeat(64));
        let stable = find_release(&api, "dev", &Want::Channel("stable".into()), "erofs").unwrap();
        assert_eq!(stable.id, "37.erofs");
        let v38 = find_release(&api, "dev", &Want::Version(38), "erofs").unwrap();
        assert_eq!(v38.version, 38);
        assert!(find_release(&api, "dev", &Want::Version(12), "erofs").is_err());
        assert!(find_release(&api, "dev", &Want::Channel("beta".into()), "erofs").is_err());
        let err =
            find_release(&api, "other", &Want::Channel("stable".into()), "erofs").unwrap_err();
        assert!(format!("{err:#}").contains("registered"));
    }

    #[test]
    fn url_variant() {
        assert_eq!(
            variant_of_url("https://cdn.x/firmware/0-2/se/37.erofs?Expires=1&Sig=a/b"),
            Some("se".into())
        );
        assert_eq!(variant_of_url("https://cdn.x/37.erofs"), None);
    }
}
