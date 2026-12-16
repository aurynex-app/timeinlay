//! macOS標準Terminalのヘルパーとの非公開パイプで、照会と最小限の観測だけを受け渡す。

use std::io::{self, BufRead, Write};

use serde::Deserialize;
use timeinlay_prototype::recordings::TerminalSessionKey;

const MAX_REPLY_BYTES: usize = 4096;

/// 前面と入力を確認した結果、または計測を継続できない理由を受け取る。
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Event {
    Changed {},
    Sample {
        sequence: u64,
        generation: u64,
        tick: u32,
        age_ms: u32,
        directory: Option<String>,
        session_key: Option<String>,
    },
    Outside {
        sequence: u64,
    },
    Unavailable {
        sequence: u64,
    },
    Locked {
        sequence: u64,
    },
    Sleeping {
        sequence: u64,
    },
    PermissionDenied {
        sequence: u64,
    },
}

impl Event {
    /// 該当する照会を特定する番号。非同期通知には番号がない。
    pub(super) fn sequence(&self) -> Option<u64> {
        match self {
            Self::Changed {} => None,
            Self::Sample { sequence, .. }
            | Self::Outside { sequence }
            | Self::Unavailable { sequence }
            | Self::Locked { sequence }
            | Self::Sleeping { sequence }
            | Self::PermissionDenied { sequence } => Some(*sequence),
        }
    }
}

/// 正の照会番号を固定形式の一行にして、ヘルパーへ直ちに送る。
pub(super) fn write_request(output: &mut impl Write, sequence: u64) -> io::Result<()> {
    if sequence == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    writeln!(output, r#"{{"sequence":{sequence}}}"#)?;
    output.flush()
}

/// サイズ制限内の完全な一行だけを読み取り、予期しない入力を計測に使わない。
pub(super) fn read_event(input: &mut impl BufRead) -> io::Result<Option<Event>> {
    let mut frame = Vec::new();
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(bytes.len());
        if frame.len() + count >= MAX_REPLY_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        frame.extend_from_slice(&bytes[..count]);
        input.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            break;
        }
    }
    let event = serde_json::from_slice::<Event>(&frame).map_err(|_| io::ErrorKind::InvalidData)?;
    if event.sequence() == Some(0)
        || matches!(&event, Event::Sample { generation: 0, .. })
        || matches!(&event, Event::Sample { directory: Some(path), .. } if
            !path.starts_with('/') || path.as_bytes().contains(&0))
        || matches!(&event, Event::Sample { directory, session_key: Some(key), .. } if
            directory.is_some() || TerminalSessionKey::parse(key).is_none())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    //! 固定の照会・応答で識別子、サイズ、場所が未知の場合を検証する。

    use super::*;

    /// 一行ずつ読み、場所が不明な標本と通知を区別する。
    #[test]
    fn parses_samples_and_changes_with_only_expected_fields() -> io::Result<()> {
        let mut output = Vec::new();
        write_request(&mut output, 17)?;
        assert_eq!(output, b"{\"sequence\":17}\n");
        assert!(write_request(&mut output, 0).is_err());
        let mut frames = "{\"kind\":\"changed\"}\n{\"kind\":\"sample\",\"sequence\":17,\"generation\":2,\"tick\":10,\"age_ms\":50,\"session_key\":\"5ad37c860b394ca18cf3a6c6437b671b\"}\n".as_bytes();
        assert_eq!(read_event(&mut frames)?, Some(Event::Changed {}));
        assert_eq!(
            read_event(&mut frames)?,
            Some(Event::Sample {
                sequence: 17,
                generation: 2,
                tick: 10,
                age_ms: 50,
                directory: None,
                session_key: Some("5ad37c860b394ca18cf3a6c6437b671b".to_owned()),
            })
        );
        assert_eq!(read_event(&mut frames)?, None);
        Ok(())
    }

    /// 余分なプライバシー情報や無効な照会を含む行を受け入れない。
    #[test]
    fn rejects_excess_invalid_and_truncated_frames() {
        for mut bytes in [
            b"{\"kind\":\"outside\",\"sequence\":0}\n".as_slice(),
            b"{\"kind\":\"changed\",\"tty\":\"synthetic\"}\n".as_slice(),
            b"{\"kind\":\"changed\"}".as_slice(),
            b"{\"kind\":\"sample\",\"sequence\":1,\"generation\":2,\"tick\":1,\"age_ms\":1,\"directory\":\"relative\"}\n".as_slice(),
            b"{\"kind\":\"sample\",\"sequence\":1,\"generation\":2,\"tick\":1,\"age_ms\":1,\"session_key\":\"/dev/ttys004\"}\n".as_slice(),
            b"{\"kind\":\"sample\",\"sequence\":1,\"generation\":2,\"tick\":1,\"age_ms\":1,\"directory\":\"/tmp\",\"session_key\":\"5ad37c860b394ca18cf3a6c6437b671b\"}\n".as_slice(),
        ] {
            assert!(read_event(&mut bytes).is_err());
        }
        assert!(read_event(&mut vec![b' '; MAX_REPLY_BYTES].as_slice()).is_err());
    }
}
