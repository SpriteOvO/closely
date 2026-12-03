// WBI signature for bilibili web APIs, ported from BililiveRecorder
//
// https://github.com/BililiveRecorder/BililiveRecorder/blob/7c223ae0ca32fe96201d18b6558ad066f8082844/BililiveRecorder.Core/Api/Http/Wbi.cs

use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail};
use md5::{Digest, Md5};
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::Mutex;

use super::Response;

const NAV_API: &str = "https://api.bilibili.com/x/web-interface/nav";

// Keys are rotated by bilibili periodically, BililiveRecorder refreshes them
// every 4 hours
const KEY_UPDATE_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

const KEY_MAP: [usize; 32] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13,
];

pub struct Wbi {
    key: Mutex<Option<(String, Instant)>>,
}

impl Wbi {
    pub const fn new() -> Self {
        Self {
            key: Mutex::const_new(None),
        }
    }

    // Rewrites the query of `url` into the signed form, the key is fetched with
    // `client` if it's not yet cached or expired
    pub async fn sign(&self, client: &reqwest::Client, url: &mut Url) -> anyhow::Result<()> {
        let key = self.key(client).await?;
        let wts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        sign_with_key(url, &key, wts);
        Ok(())
    }

    async fn key(&self, client: &reqwest::Client) -> anyhow::Result<String> {
        let mut cache = self.key.lock().await;
        if let Some((key, updated_at)) = &*cache
            && updated_at.elapsed() < KEY_UPDATE_INTERVAL
        {
            return Ok(key.clone());
        }
        let key = fetch_key(client).await?;
        *cache = Some((key.clone(), Instant::now()));
        Ok(key)
    }
}

fn sign_with_key(url: &mut Url, key: &str, wts: u64) {
    let mut query = url
        .query_pairs()
        .map(|(k, v)| {
            let v = v
                .chars()
                .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
                .collect::<String>();
            (k.into_owned(), v)
        })
        .collect::<Vec<_>>();
    query.push(("wts".into(), wts.to_string()));
    query.sort_by(|(a, _), (b, _)| a.cmp(b));

    url.query_pairs_mut().clear().extend_pairs(&query);
    let to_be_hashed = format!("{}{key}", url.query().unwrap_or_default());
    let w_rid = format!("{:x}", Md5::digest(to_be_hashed));
    url.query_pairs_mut().append_pair("w_rid", &w_rid);
}

fn mix_key(img: &str, sub: &str) -> Option<String> {
    let full = format!("{img}{sub}").into_bytes();
    KEY_MAP
        .iter()
        .map(|&i| full.get(i).map(|&b| char::from(b)))
        .collect()
}

async fn fetch_key(client: &reqwest::Client) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct NavData {
        wbi_img: WbiImg,
    }

    #[derive(Deserialize)]
    struct WbiImg {
        img_url: String,
        sub_url: String,
    }

    // e.g. "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png"
    fn file_stem(url: &str) -> Option<&str> {
        let name = url.rsplit_once('/')?.1;
        let stem = name.split_once('.')?.0;
        (!stem.is_empty()).then_some(stem)
    }

    let resp = client
        .get(NAV_API)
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
    // The response code is -101 if not logged in, but the WBI keys are still there
    let resp: Response<NavData> = serde_json::from_str(&text)
        .map_err(|err| anyhow!("failed to deserialize response: {err}, response '{text}'"))?;
    let wbi_img = resp
        .data
        .ok_or_else(|| anyhow!("response contains no data, response '{text}'"))?
        .wbi_img;

    file_stem(&wbi_img.img_url)
        .zip(file_stem(&wbi_img.sub_url))
        .and_then(|(img, sub)| mix_key(img, sub))
        .ok_or_else(|| anyhow!("failed to extract WBI keys, response '{text}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test cases from BililiveRecorder
    const IMG: &str = "7cd084941338484aae1ad9425b84077c";
    const SUB: &str = "4932caff0ff746eab6f01bf08b70ac45";
    const WTS: u64 = 1743671757;

    #[test]
    fn sign() {
        let key = mix_key(IMG, SUB).unwrap();

        let mut url =
            Url::parse("https://example.com/api?platform=web&web_location=444.7").unwrap();
        sign_with_key(&mut url, &key, WTS);
        assert_eq!(
            url.query(),
            Some(
                "platform=web&web_location=444.7&wts=1743671757&w_rid=38f74af0c2908b42d19c87710d71e0b2"
            )
        );

        let mut url =
            Url::parse("https://example.com/api?web_location=444.7&platform=we!'()*b").unwrap();
        sign_with_key(&mut url, &key, WTS);
        assert_eq!(
            url.query(),
            Some(
                "platform=web&web_location=444.7&wts=1743671757&w_rid=38f74af0c2908b42d19c87710d71e0b2"
            )
        );
    }

    #[tokio::test]
    async fn fetch() {
        let key = fetch_key(&reqwest::Client::new()).await.unwrap();
        assert_eq!(key.len(), 32);
    }
}
