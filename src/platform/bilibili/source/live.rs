use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use anyhow::{anyhow, bail, ensure};
use rand::Rng;
use reqwest::{
    Url,
    header::{self, HeaderMap, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json as json;
use spdlog::critical;
use tokio::sync::OnceCell;

use super::super::{Response, upgrade_to_https, wbi::Wbi};
use crate::{
    config::{Accessor, Validator},
    helper,
    platform::{PlatformMetadata, PlatformTrait, PlatformTraitStatic},
    source::{
        FetcherTrait, LiveStatus, LiveStatusKind, Status, StatusKind, StatusSource,
        StatusSourceUser,
    },
};

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ConfigParams {
    pub user_id: u64,
}

impl Validator for ConfigParams {
    fn validate(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl fmt::Display for ConfigParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bilibili.live:{}", self.user_id)
    }
}

// The room info API and the way of requesting it (WBI signature and headers)
// are kept the same as BililiveRecorder. Requests with other headers (e.g. our
// own user agent) are rejected by bilibili risk control with code -352.
//
// https://github.com/BililiveRecorder/BililiveRecorder/blob/7c223ae0ca32fe96201d18b6558ad066f8082844/BililiveRecorder.Core/Api/Http/HttpApiClient.cs
const LIVE_API_HOST: &str = "https://api.live.bilibili.com";
const HTTP_HEADER_ACCEPT: &str = "application/json, text/javascript, */*; q=0.01";
const HTTP_HEADER_ACCEPT_LANGUAGE: &str = "zh-CN";
const HTTP_HEADER_REFERER: &str = "https://live.bilibili.com/";
const HTTP_HEADER_ORIGIN: &str = "https://live.bilibili.com";
const HTTP_HEADER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36 Edg/132.0.0.0";

static WBI: Wbi = Wbi::new();
static BUVID3: LazyLock<String> = LazyLock::new(generate_buvid3);

#[derive(Debug, Deserialize)]
struct ResponseDataRoomInfoOld {
    roomid: u64, // 0 if the user has no live room
}

#[derive(Debug, Deserialize)]
struct ResponseDataInfoByRoom {
    room_info: ResponseDataRoomInfo,
    anchor_info: ResponseDataAnchorInfo,
}

#[derive(Debug, Deserialize)]
struct ResponseDataRoomInfo {
    uid: u64,
    room_id: u64,
    title: String,
    cover: String,        // Empty for no cover (not yet updated)
    live_status: u64,     // 0: offline, 1: online, 2: replay
    live_start_time: u64, // Unix timestamp, 0 if not online
    lock_status: u64,     // 0: normal, 1: locked (banned)
}

#[derive(Debug, Deserialize)]
struct ResponseDataAnchorInfo {
    base_info: ResponseDataAnchorBaseInfo,
}

#[derive(Debug, Deserialize)]
struct ResponseDataAnchorBaseInfo {
    uname: String,
}

pub struct Fetcher {
    params: Accessor<ConfigParams>,
    room_id: OnceCell<u64>,
}

impl PlatformTraitStatic for Fetcher {
    fn metadata() -> PlatformMetadata {
        PlatformMetadata {
            display_name: "bilibili 直播",
        }
    }
}

impl FetcherTrait for Fetcher {
    fn fetch_status(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<Status>> + Send + '_>> {
        Box::pin(self.fetch_status_impl())
    }
}

impl fmt::Display for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.params)
    }
}

impl Fetcher {
    pub fn new(params: Accessor<ConfigParams>) -> Self {
        Self {
            params,
            room_id: OnceCell::new(),
        }
    }

    async fn fetch_status_impl(&self) -> anyhow::Result<Status> {
        // The room ID of a user never changes, so only fetch it once
        let room_id = *self
            .room_id
            .get_or_try_init(|| fetch_room_id(self.params.user_id))
            .await
            .map_err(|err| anyhow!("failed to fetch room id: {err}"))?;

        let data = fetch_room_info(room_id).await?;
        ensure!(
            data.room_info.uid == self.params.user_id,
            "UNEXPECTED! room '{room_id}' belongs to another user '{}'",
            data.room_info.uid
        );
        Ok(self.room_data_into_status(data))
    }

    fn room_data_into_status(&self, data: ResponseDataInfoByRoom) -> Status {
        let ResponseDataInfoByRoom {
            room_info: room,
            anchor_info,
        } = data;
        let uname = anchor_info.base_info.uname;

        Status::new(
            StatusKind::Live(LiveStatus {
                kind: match (room.lock_status, room.live_status) {
                    (1, _) => LiveStatusKind::Banned,
                    (0, 0 | 2) => LiveStatusKind::Offline,
                    (0, 1) => LiveStatusKind::Online {
                        start_time: (room.live_start_time != 0).then(|| {
                            SystemTime::UNIX_EPOCH + Duration::from_secs(room.live_start_time)
                        }),
                    },
                    _ => {
                        critical!("unexpected live status", kv: { room:? });
                        LiveStatusKind::Offline
                    }
                },
                title: room.title,
                streamer_name: uname.clone(),
                cover_image_url: if !room.cover.is_empty() {
                    upgrade_to_https(&room.cover)
                } else {
                    "https://i1.hdslb.com/bfs/static/blive/live-assets/common/images/no-cover.png"
                        .into()
                },
                live_url: format!("https://live.bilibili.com/{}", room.room_id),
            }),
            StatusSource {
                platform: self.metadata(),
                user: Some(StatusSourceUser {
                    display_name: uname,
                    profile_url: format!("https://space.bilibili.com/{}", self.params.user_id),
                }),
            },
        )
    }
}

fn live_request_client() -> anyhow::Result<reqwest::Client> {
    helper::reqwest_client_with(|builder| {
        builder.default_headers(HeaderMap::from_iter([
            (header::ACCEPT, HeaderValue::from_static(HTTP_HEADER_ACCEPT)),
            (
                header::ACCEPT_LANGUAGE,
                HeaderValue::from_static(HTTP_HEADER_ACCEPT_LANGUAGE),
            ),
            (header::ORIGIN, HeaderValue::from_static(HTTP_HEADER_ORIGIN)),
            (
                header::REFERER,
                HeaderValue::from_static(HTTP_HEADER_REFERER),
            ),
            (
                header::USER_AGENT,
                HeaderValue::from_static(HTTP_HEADER_USER_AGENT),
            ),
            (
                header::COOKIE,
                HeaderValue::from_str(&format!("buvid3={}", *BUVID3)).unwrap(),
            ),
        ]))
    })
}

// Ported from BililiveRecorder `Buvid.GenerateLocalId`, used when no cookie is
// configured
fn generate_buvid3() -> String {
    let mut rng = rand::rng();
    let mut hex = |len: usize| {
        (0..len)
            .map(|_| {
                char::from_digit(rng.random_range(0..16), 16)
                    .unwrap()
                    .to_ascii_uppercase()
            })
            .collect::<String>()
    };
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!(
        "{}-{}-{}-{}-{}{:05}infoc",
        hex(8),
        hex(4),
        hex(4),
        hex(4),
        hex(12),
        millis % 100000
    )
}

async fn fetch_api<T: DeserializeOwned>(client: &reqwest::Client, url: Url) -> anyhow::Result<T> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|err| anyhow!("failed to send request: {err}"))?;

    let status = resp.status();
    if !status.is_success() {
        bail!("response status is not success: {resp:?}");
    }

    let text = resp
        .text()
        .await
        .map_err(|err| anyhow!("failed to obtain text from response: {err}"))?;
    // Check the code first, as `data` may be in a different shape on error
    let resp: Response<json::Value> = json::from_str(&text)
        .map_err(|err| anyhow!("failed to deserialize response: {err}, response '{text}'"))?;
    ensure!(resp.code == 0, "response contains error, response '{text}'");

    let data = resp
        .data
        .ok_or_else(|| anyhow!("response contains no data, response '{text}'"))?;
    json::from_value(data)
        .map_err(|err| anyhow!("failed to deserialize response data: {err}, response '{text}'"))
}

// BililiveRecorder works with room IDs directly, this API is only used to look
// up the room ID of a user
async fn fetch_room_id(user_id: u64) -> anyhow::Result<u64> {
    let url = Url::parse(&format!(
        "{LIVE_API_HOST}/room/v1/Room/getRoomInfoOld?mid={user_id}"
    ))?;
    let data: ResponseDataRoomInfoOld = fetch_api(&live_request_client()?, url).await?;
    ensure!(data.roomid != 0, "user '{user_id}' has no live room");
    Ok(data.roomid)
}

async fn fetch_room_info(room_id: u64) -> anyhow::Result<ResponseDataInfoByRoom> {
    let client = live_request_client()?;
    let mut url = Url::parse(&format!(
        "{LIVE_API_HOST}/xlive/web-room/v1/index/getInfoByRoom?room_id={room_id}&web_location=444.8"
    ))?;
    WBI.sign(&client, &mut url)
        .await
        .map_err(|err| anyhow!("failed to sign request with WBI: {err}"))?;
    fetch_api(&client, url).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buvid3() {
        let buvid3 = generate_buvid3();
        assert_eq!(buvid3.len(), 46);
        assert!(buvid3.ends_with("infoc"));
    }

    #[tokio::test]
    async fn deser() {
        let room_id = fetch_room_id(9617619).await.unwrap();
        assert_eq!(room_id, 5440);
        let data = fetch_room_info(room_id).await.unwrap();
        assert_eq!(data.room_info.uid, 9617619);
        assert_eq!(data.room_info.room_id, room_id);

        assert!(fetch_room_id(99999999999).await.is_err());
    }
}
