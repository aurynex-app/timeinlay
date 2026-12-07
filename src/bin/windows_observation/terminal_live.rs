//! 起動した試験用PowerShellだけを観測し、入力内容を読まず実際の入力時刻で計測する。

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use timeinlay_prototype::windows_session::{SessionInput, last_input};

use super::terminal_pairing::{
    FocusedPane, PairingWindow, confirm_response, focused_pane, write_result,
};
use super::terminal_pipe::{LocationCode, TerminalPipe};
use super::terminal_recording::LiveRecording;
use super::terminal_tabs::{FocusSubscription, TerminalTabs};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// 起動時に実機で照合したペインと、そのPowerShellのパイプ。
pub(super) struct TrialPane<'a> {
    pub(super) control: FocusedPane,
    pub(super) pipe: &'a mut TerminalPipe,
}

/// フォーカスを取り直したか判定するための、入力先と通知世代。
#[derive(PartialEq, Eq)]
struct FocusContext {
    pane: FocusedPane,
    focus_epoch: u64,
}

/// 前面と作業場所を照合した時のセッションの入力時刻。
struct LiveSample {
    context: FocusContext,
    observed_at: Instant,
    input: SessionInput,
    location: LocationCode,
}

/// 実入力で開いた試験区間を確認し、終了時に記録の区分と秒数を表示する。
pub(super) fn run(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
    mut panes: [TrialPane<'_>; 2],
    directory: &Path,
    fixtures: [&Path; 2],
    duration: Duration,
) -> Result<(), &'static str> {
    let focus = tabs
        .watch_focus()
        .ok_or("入力先の変更通知を登録できませんでした。")?;
    let mut recording = LiveRecording::new(directory, fixtures)?;
    let mut last_context = None;
    let mut confirmed_count = 0;
    let start_utc_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .ok_or("試験開始時刻を取得できませんでした。")?;
    write_result(&format!(
        "入力時刻を使う試験を{}秒間行います。",
        duration.as_secs()
    ))?;
    let started = Instant::now();
    let deadline = started + duration;
    while Instant::now() < deadline && panes.iter().any(|pane| pane.pipe.live_peer_is_current()) {
        let attempt_started = Instant::now();
        let sample = observe(tabs, &focus, foreground, &mut panes);
        if Instant::now() >= deadline {
            break;
        }
        // 試験中の経過には単調時計を使い、入力時刻を読んだ時点から先だけを記録する。
        if let Some(sample) = sample {
            let at_utc_ms =
                start_utc_ms + sample.observed_at.duration_since(started).as_millis() as i64;
            if last_context.as_ref() != Some(&sample.context) {
                recording.unavailable(at_utc_ms)?;
                last_context = Some(sample.context);
            }
            recording.confirm(
                at_utc_ms,
                sample.input.tick,
                sample.input.age_ms,
                sample.location,
            )?;
            confirmed_count += 1;
        } else if last_context.take().is_some() {
            recording.unavailable(start_utc_ms + started.elapsed().as_millis() as i64)?;
        }
        let next = (attempt_started + SAMPLE_INTERVAL).min(deadline);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    let entries = recording.finish()?;
    write_result(&format!(
        "照合できた観測は{confirmed_count}回、確定した試験記録は{}件です。",
        entries.len()
    ))?;
    for entry in entries {
        let seconds = (entry.ended_at_utc_ms - entry.started_at_utc_ms) / 1_000;
        write_result(&format!(
            "試験記録 {}　対象 {}　{}秒",
            entry.id,
            entry.target.label(),
            seconds
        ))?;
    }
    Ok(())
}

/// 起動時に照合済みのペインだけを照会し、入力時刻を読む間も前面と世代が変わらないことを確かめる。
fn observe(
    tabs: &TerminalTabs,
    focus: &FocusSubscription<'_>,
    foreground: &impl Fn() -> Option<PairingWindow>,
    panes: &mut [TrialPane<'_>; 2],
) -> Option<LiveSample> {
    let focus_epoch = focus.epoch()?;
    let pane = focused_pane(tabs, foreground)?;
    let pipe = &mut panes
        .iter_mut()
        .find(|known| known.control.is_same_control(&pane))?
        .pipe;
    let response = pipe.live_request().ok()??;
    if focus.epoch() != Some(focus_epoch) {
        return None;
    }
    let location = confirm_response(tabs, foreground, &pane, pipe, response).ok()??;
    let observed_at = Instant::now();
    let input = last_input()?;
    if focused_pane(tabs, foreground).as_ref() != Some(&pane) || focus.epoch() != Some(focus_epoch)
    {
        return None;
    }
    Some(LiveSample {
        context: FocusContext { pane, focus_epoch },
        observed_at,
        input,
        location,
    })
}
