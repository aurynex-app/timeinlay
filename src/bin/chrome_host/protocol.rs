//! Chrome Native Messaging の標準入出力を、計測用の小さなメッセージに制限する。

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

const MAX_TRIAL_FRAME_BYTES: usize = 4 * 1024;
const MAX_CATALOG_FRAME_BYTES: usize = 8 * 1024;

/// ブラウザーに現在の文書を照会し、終了時はSQLiteから読み直した件数を知らせる。
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Request {
    Sample {
        sequence: u64,
    },
    Result {
        a_records: usize,
        b_records: usize,
    },
    #[cfg(any(windows, target_os = "macos"))]
    CatalogReady {},
    #[cfg(any(windows, target_os = "macos"))]
    CatalogStopped {},
}

/// 拡張が返す照会結果と、照会を失効させる切替・終了の通知。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Response {
    Document {
        sequence: u64,
        service: String,
        document_id: String,
    },
    Outside {
        sequence: u64,
    },
    Unavailable {
        sequence: u64,
    },
    Invalidated {},
    Stop {},
    StartCatalog {
        #[serde(default)]
        wait_for_desktop: bool,
    },
}

/// 固定長ヘッダーを読み、診断・案件の各上限を超える本文や未知の項目を拒否する。
pub(super) fn read_response(
    input: &mut impl Read,
    catalog_mode: &AtomicBool,
) -> io::Result<Option<Response>> {
    let mut size = [0; 4];
    match input.read_exact(&mut size[..1]) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    input.read_exact(&mut size[1..])?;
    let size = u32::from_ne_bytes(size) as usize;
    let maximum = if catalog_mode.load(Ordering::Acquire) {
        MAX_CATALOG_FRAME_BYTES
    } else {
        MAX_TRIAL_FRAME_BYTES
    };
    if size == 0 || size > maximum {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = [0; MAX_CATALOG_FRAME_BYTES];
    input.read_exact(&mut body[..size])?;
    serde_json::from_slice(&body[..size])
        .map(Some)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

/// JSONをネイティブバイト順の長さで囲み、Chromeへ直ちに送る。
pub(super) fn write_request(output: &mut impl Write, request: &Request) -> io::Result<()> {
    let body = serde_json::to_vec(request).map_err(|_| io::ErrorKind::InvalidData)?;
    let size = u32::try_from(body.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    output.write_all(&size.to_ne_bytes())?;
    output.write_all(&body)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    //! モード指定の厳格さと、案件計測用に認める文書識別子の上限を確認する。

    use super::*;

    /// JSON本文に、Native Messagingで使う4バイトの長さを付ける。
    fn frame(body: &[u8]) -> Vec<u8> {
        let mut frame = (body.len() as u32).to_ne_bytes().to_vec();
        frame.extend_from_slice(body);
        frame
    }

    /// 開始フレームに任意のDBパスを追加できず、4KiB超の文書応答は案件でだけ読める。
    #[test]
    fn catalog_frames_remain_bounded_and_reject_extra_options() -> io::Result<()> {
        let catalog_mode = AtomicBool::new(false);
        let start = frame(br#"{"kind":"start_catalog"}"#);
        assert!(matches!(
            read_response(&mut start.as_slice(), &catalog_mode)?,
            Some(Response::StartCatalog {
                wait_for_desktop: false
            })
        ));
        let startup = frame(br#"{"kind":"start_catalog","wait_for_desktop":true}"#);
        assert!(matches!(
            read_response(&mut startup.as_slice(), &catalog_mode)?,
            Some(Response::StartCatalog {
                wait_for_desktop: true
            })
        ));
        let extra = frame(br#"{"kind":"start_catalog","path":"test.sqlite3"}"#);
        assert!(read_response(&mut extra.as_slice(), &catalog_mode).is_err());
        let document_id = "A".repeat(4_096);
        let frame = frame(format!(r#"{{"kind":"document","sequence":2,"service":"docs","document_id":"{document_id}"}}"#).as_bytes());
        assert!(read_response(&mut frame.as_slice(), &catalog_mode).is_err());
        catalog_mode.store(true, Ordering::Release);
        assert!(matches!(
            read_response(&mut frame.as_slice(), &catalog_mode)?,
            Some(Response::Document { sequence: 2, .. })
        ));
        assert!(read_response(&mut (8_193_u32.to_ne_bytes().as_slice()), &catalog_mode).is_err());
        Ok(())
    }
}
