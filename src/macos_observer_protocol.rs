//! macOSの観測ヘルパーと照会番号・前面の確認だけを改行区切りJSONで交換する。

use std::io::{self, BufRead, Read, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::window_input::WindowInput;

const MAX_LINE_BYTES: usize = 256;

/// 起動元を検証した通知、前面を失効させる通知、または指定した照会への応答。
pub(super) enum Event {
    Ready,
    Changed,
    Reply {
        sequence: u64,
        observation: Option<MacInputSample>,
        blocked: Option<Blocked>,
    },
}

/// 同じ前面の Codex で確認した状態だけを受け取る。文書やボタンの表示文字列は受け取らない。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct CodexSurface {
    pub(super) prompt: bool,
    pub(super) generating: bool,
}

/// Swiftが取得した入力の経過と、その基準となるシステムの単調時刻。
#[derive(Clone, Copy)]
pub(super) struct MacInputSample {
    pub(super) window_id: usize,
    pub(super) codex: Option<CodexSurface>,
    generation: u64,
    tick: u32,
    age_ms: u32,
    sampled_at_uptime_ms: u64,
}

impl MacInputSample {
    /// 今回の照会内で取得した標本を、受信側の単調時計上の取得時刻に変換する。
    pub(super) fn into_window_input(
        self,
        requested_uptime_ms: u64,
        received_uptime_ms: u64,
        received_at: Instant,
    ) -> Option<WindowInput> {
        if requested_uptime_ms == 0 || self.sampled_at_uptime_ms < requested_uptime_ms {
            return None;
        }
        let elapsed_ms = received_uptime_ms.checked_sub(self.sampled_at_uptime_ms)?;
        let last_input_ms = self
            .sampled_at_uptime_ms
            .checked_sub(u64::from(self.age_ms))?;
        if last_input_ms as u32 != self.tick {
            return None;
        }
        Some(WindowInput {
            window_id: self.window_id,
            generation: self.generation,
            tick: self.tick,
            age_ms: self.age_ms,
            sampled_at: received_at.checked_sub(Duration::from_millis(elapsed_ms))?,
        })
    }
}

/// 観測を止めた理由のうち、利用者向けの状態表示へ反映するもの。
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Blocked {
    Locked,
    Sleeping,
    PermissionDenied,
    VscodeWindowUnconfirmed,
    Unconfirmed,
}

/// ヘルパーが返すJSONの項目と整数の範囲を検証する。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Ready {},
    Changed {},
    Unavailable {
        sequence: NonZeroU64,
        blocked: Option<Blocked>,
    },
    Sample {
        sequence: NonZeroU64,
        window_id: NonZeroUsize,
        codex: Option<CodexSurface>,
        generation: u64,
        tick: u32,
        age_ms: u32,
        sampled_at_uptime_ms: NonZeroU64,
    },
}

/// 照会番号と適用する観測条件を1行で書き、直ちに読み取れるようにする。
pub(super) fn write_request(
    output: &mut impl Write,
    sequence: u64,
    catalog: bool,
) -> io::Result<()> {
    if sequence == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    writeln!(output, "{{\"sequence\":{sequence},\"catalog\":{catalog}}}")?;
    output.flush()
}

/// 改行を含めて256バイトまで読み、壊れた応答を定型のエラーで拒否する。
pub(super) fn read_event(input: &mut impl BufRead) -> io::Result<Option<Event>> {
    let mut line = Vec::new();
    let length = input
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if length == 0 {
        return Ok(None);
    }
    if length > MAX_LINE_BYTES || !line.ends_with(b"\n") {
        return Err(io::ErrorKind::InvalidData.into());
    }

    let message = serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData)?;
    let event = match message {
        Message::Ready {} => Event::Ready,
        Message::Changed {} => Event::Changed,
        Message::Unavailable { sequence, blocked } => Event::Reply {
            sequence: sequence.get(),
            observation: None,
            blocked,
        },
        Message::Sample {
            sequence,
            window_id,
            codex,
            generation,
            tick,
            age_ms,
            sampled_at_uptime_ms,
        } => Event::Reply {
            sequence: sequence.get(),
            observation: Some(MacInputSample {
                window_id: window_id.get(),
                codex,
                generation,
                tick,
                age_ms,
                sampled_at_uptime_ms: sampled_at_uptime_ms.get(),
            }),
            blocked: None,
        },
    };
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    //! 照会の行形式、応答に許可した項目と受信サイズの境界を確認する。

    use std::io::Cursor;

    use super::*;

    /// 照会番号を小さなJSONとして書き、ゼロの照会を送らないことを確認する。
    #[test]
    fn writes_only_a_nonzero_sequence() -> io::Result<()> {
        let mut output = Vec::new();
        write_request(&mut output, 12, true)?;
        assert_eq!(output, b"{\"sequence\":12,\"catalog\":true}\n");
        assert_eq!(
            write_request(&mut output, 0, false)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(output, b"{\"sequence\":12,\"catalog\":true}\n");
        Ok(())
    }

    /// 切替通知と照会不能、入力を含む観測を順に区別して読み取る。
    #[test]
    fn reads_event_lines_and_all_sample_fields() -> io::Result<()> {
        let mut input = Cursor::new(
            b"{\"kind\":\"ready\"}\n\
              {\"kind\":\"changed\"}\n\
              {\"kind\":\"unavailable\",\"sequence\":16,\"blocked\":\"locked\"}\n\
              {\"kind\":\"unavailable\",\"sequence\":18,\"blocked\":\"vscode_window_unconfirmed\"}\n\
              {\"kind\":\"sample\",\"sequence\":17,\"window_id\":123,\"generation\":0,\"tick\":4294967295,\"age_ms\":42,\"sampled_at_uptime_ms\":4294967337}\n",
        );
        assert!(matches!(read_event(&mut input)?, Some(Event::Ready)));
        assert!(matches!(read_event(&mut input)?, Some(Event::Changed)));
        assert!(matches!(
            read_event(&mut input)?,
            Some(Event::Reply {
                sequence: 16,
                observation: None,
                blocked: Some(Blocked::Locked),
            })
        ));
        assert!(matches!(
            read_event(&mut input)?,
            Some(Event::Reply {
                sequence: 18,
                observation: None,
                blocked: Some(Blocked::VscodeWindowUnconfirmed),
            })
        ));
        let Some(Event::Reply {
            sequence,
            observation: Some(sample),
            blocked: None,
        }) = read_event(&mut input)?
        else {
            panic!("入力情報を含む試験応答を読み取れませんでした。");
        };
        assert_eq!(sequence, 17);
        assert_eq!(sample.window_id, 123);
        assert!(sample.codex.is_none());
        assert_eq!(sample.generation, 0);
        assert_eq!(sample.tick, u32::MAX);
        assert_eq!(sample.age_ms, 42);
        assert_eq!(sample.sampled_at_uptime_ms, u64::from(u32::MAX) + 42);
        assert!(read_event(&mut input)?.is_none());
        Ok(())
    }

    /// 指示の内容や任意の項目をプロセス間に流さず、2つの真偽値だけを受理する。
    #[test]
    fn codex_sample_requires_both_flags_and_no_content() -> io::Result<()> {
        let line = |state: &str| {
            Cursor::new(format!(
                "{{\"kind\":\"sample\",\"sequence\":1,\"window_id\":123,\"generation\":0,\"tick\":2,\"age_ms\":3,\"sampled_at_uptime_ms\":5,\"codex\":{state}}}\n"
            ))
        };
        let Some(Event::Reply {
            observation: Some(sample),
            ..
        }) = read_event(&mut line(r#"{"prompt":true,"generating":false}"#))?
        else {
            panic!("Codex の標本がありません");
        };
        assert_eq!(
            sample.codex,
            Some(CodexSurface {
                prompt: true,
                generating: false
            })
        );
        for state in [
            r#"{"prompt":true}"#,
            r#"{"prompt":"text","generating":true}"#,
            r#"{"prompt":true,"generating":false,"text":"private"}"#,
        ] {
            assert!(read_event(&mut line(state)).is_err());
        }
        Ok(())
    }

    /// 取得前の遅れを加えず、受信までの遅れと照合までの経過だけで最後の入力時刻を保つ。
    #[test]
    fn preserves_the_input_origin_across_different_ipc_delays() -> Result<(), &'static str> {
        let epoch = Instant::now();
        let confirmed = epoch + Duration::from_millis(250);
        for (requested, sampled, received) in [(10_000, 10_100, 10_190), (10_030, 10_140, 10_160)] {
            let sample = MacInputSample {
                window_id: 1,
                codex: None,
                generation: 0,
                tick: 10_000,
                age_ms: (sampled - 10_000) as u32,
                sampled_at_uptime_ms: sampled,
            };
            let received_at = epoch + Duration::from_millis(received - 10_000);
            let input = sample
                .into_window_input(requested, received, received_at)
                .and_then(|input| input.confirmed_input(10_250, confirmed))
                .ok_or("試験用の入力時刻を照合できませんでした。")?;
            assert_eq!(input.sampled_age_ms, sample.age_ms);
            assert_eq!(input.age_ms, 250);
            assert!(
                sample
                    .into_window_input(sampled + 1, received, received_at)
                    .is_none()
            );
            assert!(
                sample
                    .into_window_input(requested, sampled - 1, received_at)
                    .is_none()
            );
            let invalid_tick = MacInputSample {
                tick: 9_999,
                ..sample
            };
            assert!(
                invalid_tick
                    .into_window_input(requested, received, received_at)
                    .is_none()
            );
        }
        Ok(())
    }

    /// 許可リスト外の項目と、識別子や入力時刻の範囲を外れた応答を拒否する。
    #[test]
    fn rejects_unknown_fields_and_invalid_numbers() {
        let invalid_lines = [
            "{\"kind\":\"changed\",\"sequence\":1}\n",
            "{\"kind\":\"changed\",\"kind\":\"changed\"}\n",
            "{\"kind\":\"unavailable\",\"sequence\":0}\n",
            "{\"kind\":\"unavailable\",\"sequence\":1,\"other\":true}\n",
            "{\"kind\":\"sample\",\"sequence\":0,\"window_id\":1,\"generation\":0,\"tick\":0,\"age_ms\":0,\"sampled_at_uptime_ms\":1}\n",
            "{\"kind\":\"sample\",\"sequence\":1,\"window_id\":0,\"generation\":0,\"tick\":0,\"age_ms\":0,\"sampled_at_uptime_ms\":1}\n",
            "{\"kind\":\"sample\",\"sequence\":1,\"window_id\":1,\"generation\":0,\"tick\":4294967296,\"age_ms\":0,\"sampled_at_uptime_ms\":1}\n",
            "{\"kind\":\"sample\",\"sequence\":1,\"window_id\":1,\"generation\":0,\"tick\":0,\"sampled_at_uptime_ms\":1}\n",
            "{\"kind\":\"sample\",\"sequence\":1,\"window_id\":1,\"generation\":0,\"tick\":0,\"age_ms\":0}\n",
            "{\"kind\":\"sample\",\"sequence\":1,\"window_id\":1,\"generation\":0,\"tick\":0,\"age_ms\":0,\"sampled_at_uptime_ms\":0}\n",
            "{\"kind\":\"other\"}\n",
        ];
        for line in invalid_lines {
            assert_eq!(
                read_event(&mut Cursor::new(line.as_bytes()))
                    .err()
                    .map(|error| error.kind()),
                Some(io::ErrorKind::InvalidData)
            );
        }
    }

    /// 改行を含む最大長まで受け付け、途中のEOFや最大長を超える応答を拒否する。
    #[test]
    fn bounds_lines_and_rejects_truncated_records() -> io::Result<()> {
        let mut line = b"{\"kind\":\"changed\"}".to_vec();
        assert_eq!(
            read_event(&mut Cursor::new(&line))
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        line.resize(MAX_LINE_BYTES - 1, b' ');
        line.push(b'\n');
        assert!(matches!(
            read_event(&mut Cursor::new(&line))?,
            Some(Event::Changed)
        ));

        let mut overlong = Cursor::new(vec![b' '; 2 * MAX_LINE_BYTES]);
        assert_eq!(
            read_event(&mut overlong).err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(overlong.position(), (MAX_LINE_BYTES + 1) as u64);
        Ok(())
    }
}
