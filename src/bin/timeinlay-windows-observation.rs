//! Windows 11の観測信号を表示し、指定時は試験用SQLiteへの計測を検証する。

use std::process::ExitCode;

#[cfg(windows)]
#[path = "windows_observation/terminal_catalog.rs"]
mod terminal_catalog;
#[cfg(windows)]
#[path = "windows_observation/terminal_live.rs"]
mod terminal_live;
#[cfg(windows)]
#[path = "windows_observation/terminal_pairing.rs"]
mod terminal_pairing;
#[cfg(windows)]
#[path = "windows_observation/terminal_pipe.rs"]
mod terminal_pipe;
#[cfg(windows)]
#[path = "windows_observation/terminal_recording.rs"]
mod terminal_recording;
#[cfg(windows)]
#[path = "windows_observation/terminal_tabs.rs"]
mod terminal_tabs;

/// Windows 11 の診断を起動し、起動や観測のエラーを日本語で知らせる。
#[cfg(windows)]
fn main() -> ExitCode {
    match windows::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// 対応する OS で診断するよう案内する。
#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("この観測ツールは Windows 11 で実行してください。");
    ExitCode::FAILURE
}

/// 診断 CLI に必要な Win32 の観測処理をまとめる。
#[cfg(windows)]
mod windows {
    use std::fmt::Arguments;
    use std::io::{self, Write};
    use std::num::NonZeroUsize;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::PathBuf;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use chrono::{DateTime, SecondsFormat};
    use timeinlay_prototype::windows_lifecycle::{LifecycleMonitor, LifecycleSignal};
    use timeinlay_prototype::windows_session::{
        is_active_unlocked_session, last_input, process_session_id,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::terminal_pairing::{self, PairingWindow, TerminalTrialMode};
    use super::terminal_tabs::TerminalTabs;

    const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
    const OUTPUT_ERROR: &str = "観測結果を標準出力に書き込めませんでした。";
    const USAGE: &str = "使い方: timeinlay-windows-observation [--samples 件数] [--terminal-tabs]\n\
                         または timeinlay-windows-observation [--terminal-pairing|--terminal-recording|--terminal-prompt] <試験用スクリプト>\n\
                         または timeinlay-windows-observation --terminal-live <試験用スクリプト> <試験秒数 5–120>\n\
                         または timeinlay-windows-observation --terminal-catalog <案件DBの絶対パス>";

    /// 定期観測の設定と、明示された試験を保持する。
    #[derive(Default)]
    struct Options {
        sample_count: Option<NonZeroUsize>,
        terminal_tabs: bool,
        terminal_trial: Option<(TerminalTrialMode, PathBuf)>,
        terminal_catalog: Option<PathBuf>,
    }

    /// オプションを読み、ヘルプを表示した場合は観測を開始しない。
    fn read_options() -> Result<Option<Options>, &'static str> {
        let mut arguments = std::env::args_os().skip(1);
        let mut options = Options::default();
        while let Some(argument) = arguments.next() {
            match argument.to_str() {
                Some("--samples") if options.sample_count.is_none() => {
                    options.sample_count = Some(
                        arguments
                            .next()
                            .and_then(|arg| arg.to_str()?.parse::<NonZeroUsize>().ok())
                            .ok_or("--samples には 1 以上の整数を指定してください。")?,
                    );
                }
                Some("--terminal-tabs") if !options.terminal_tabs => options.terminal_tabs = true,
                Some("--terminal-pairing") if options.terminal_trial.is_none() => {
                    options.terminal_trial = Some((
                        TerminalTrialMode::Pairing,
                        arguments.next().ok_or(USAGE)?.into(),
                    ));
                }
                Some("--terminal-recording") if options.terminal_trial.is_none() => {
                    options.terminal_trial = Some((
                        TerminalTrialMode::Recording,
                        arguments.next().ok_or(USAGE)?.into(),
                    ));
                }
                Some("--terminal-prompt") if options.terminal_trial.is_none() => {
                    options.terminal_trial = Some((
                        TerminalTrialMode::Prompt,
                        arguments.next().ok_or(USAGE)?.into(),
                    ));
                }
                Some("--terminal-live") if options.terminal_trial.is_none() => {
                    let script = arguments.next().ok_or(USAGE)?.into();
                    let seconds = arguments
                        .next()
                        .and_then(|arg| arg.to_str()?.parse::<u64>().ok())
                        .filter(|seconds| (5..=120).contains(seconds))
                        .ok_or("試験秒数には5から120までの整数を指定してください。")?;
                    options.terminal_trial = Some((
                        TerminalTrialMode::Live(Duration::from_secs(seconds)),
                        script,
                    ));
                }
                Some("--terminal-catalog") if options.terminal_catalog.is_none() => {
                    options.terminal_catalog = Some(arguments.next().ok_or(USAGE)?.into());
                }
                Some("-h" | "--help") => {
                    writeln!(
                        io::stdout().lock(),
                        "{USAGE}\n件数を省略した場合は Ctrl+C まで観測します。\n\
                         --terminal-tabs を指定すると Windows Terminal の選択タブと入力フォーカス中のペインの変化も表示します。"
                    )
                    .map_err(|_| OUTPUT_ERROR)?;
                    return Ok(None);
                }
                _ => return Err(USAGE),
            }
        }
        if options.terminal_trial.is_some()
            && (options.sample_count.is_some() || options.terminal_tabs)
        {
            return Err(USAGE);
        }
        if options.terminal_catalog.is_some()
            && (options.sample_count.is_some()
                || options.terminal_tabs
                || options.terminal_trial.is_some())
        {
            return Err(USAGE);
        }
        Ok(Some(options))
    }

    /// 指定件数または終了まで観測し、明示指定時だけタブの読み取りを開始する。
    pub(super) fn run() -> Result<(), &'static str> {
        let Some(options) = read_options()? else {
            return Ok(());
        };
        if let Some(database) = options.terminal_catalog {
            let monitor = LifecycleMonitor::start(|_| {})?;
            let session = process_session_id(std::process::id())
                .ok_or("現在のWindowsセッションを確認できませんでした。")?;
            return super::terminal_catalog::run(&database, &monitor, || {
                pairing_window(&monitor, session)
            });
        }
        if let Some((mode, script)) = options.terminal_trial {
            let monitor = LifecycleMonitor::start(|_| {})?;
            let session = process_session_id(std::process::id())
                .ok_or("現在のWindowsセッションを確認できませんでした。")?;
            return terminal_pairing::run(&script, mode, || pairing_window(&monitor, session));
        }
        let mut tabs = options.terminal_tabs.then(TabProbe::new).transpose()?;

        let (signal_sender, signals) = mpsc::channel();
        let monitor = LifecycleMonitor::start(move |signal| {
            let _ = signal_sender.send((SystemTime::now(), signal));
        })?;
        write_line(format_args!("観測開始（ロックと電源の初期状態は未判定）"))?;
        write_line(format_args!("現在のセッションの通知を登録しました"))?;
        let mut remaining = options.sample_count.map(NonZeroUsize::get);
        let mut next_sample = Instant::now();
        loop {
            if monitor.snapshot().is_none() {
                return Err("Windows のセッションと電源の通知を監視できなくなりました。");
            }

            if Instant::now() >= next_sample {
                write_sample(&monitor, tabs.as_mut())?;
                if let Some(count) = remaining.as_mut() {
                    *count -= 1;
                    if *count == 0 {
                        break;
                    }
                }
                next_sample = Instant::now() + SAMPLE_INTERVAL;
            }

            match signals.recv_timeout(next_sample.saturating_duration_since(Instant::now())) {
                Ok((received_at, signal)) => write_signal(received_at, signal)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Windows のセッションと電源の通知を監視できなくなりました。");
                }
            }
        }
        drop(monitor);
        write_line(format_args!("観測終了"))
    }

    /// 通知の世代が変わらない間に照合できた、前面のTerminalウィンドウを返す。
    fn pairing_window(monitor: &LifecycleMonitor, session: u32) -> Option<PairingWindow> {
        let state = monitor
            .snapshot()
            .filter(|state| !state.locked && !state.sleeping)?;
        let window = foreground_window()?;
        (matches!(window.app, ForegroundApp::Terminal)
            && process_session_id(window.process_id) == Some(session)
            && is_active_unlocked_session(session)
            && window.is_current()
            && monitor.snapshot() == Some(state))
        .then_some(PairingWindow {
            handle: window.handle,
            process_id: window.process_id,
            generation: state.generation,
        })
    }

    /// 共通監視で得た通知を、診断用の種別と受信時刻で表示する。
    fn write_signal(received_at: SystemTime, signal: LifecycleSignal) -> Result<(), &'static str> {
        let label = match signal {
            LifecycleSignal::Lock => "画面のロック通知",
            LifecycleSignal::Unlock => "画面のロック解除通知",
            LifecycleSignal::Suspend => "システムのスリープ通知",
            LifecycleSignal::ResumeAutomatic => "システムの自動復帰通知",
            LifecycleSignal::ResumeUser => "操作を伴うシステムの復帰通知",
            LifecycleSignal::ForegroundChanged => "前面ウィンドウの切替通知",
        };
        write_line_at(received_at, format_args!("{label}"))
    }

    /// 前面の分類と現在のセッションでの入力経過を、一件の観測として表示する。
    fn write_sample(
        monitor: &LifecycleMonitor,
        tabs: Option<&mut TabProbe>,
    ) -> Result<(), &'static str> {
        let foreground = foreground_window();
        let foreground_label = foreground.map_or("取得不可", |window| window.app.label());
        let input_age = last_input().map_or_else(
            || "取得不可".to_owned(),
            |input| format!("{}.{:03}秒", input.age_ms / 1_000, input.age_ms % 1_000),
        );
        if let Some(tabs) = tabs {
            let selection = tabs.sample(monitor, foreground);
            write_line(format_args!(
                "定期観測\t前面={foreground_label}\tセッションの最終操作から={input_age}\tTerminal選択タブ={}\tTerminal入力ペイン={}",
                selection.tab, selection.pane
            ))
        } else {
            write_line(format_args!(
                "定期観測\t前面={foreground_label}\tセッションの最終操作から={input_age}"
            ))
        }
    }

    /// 前面プロセスの実行ファイル名で診断用に分類した候補。
    #[derive(Clone, Copy)]
    enum ForegroundApp {
        Code,
        Terminal,
        Other,
    }

    impl ForegroundApp {
        /// 実行ファイル名の代わりに表示する分類を返す。
        fn label(self) -> &'static str {
            match self {
                Self::Code => "VS Code候補",
                Self::Terminal => "Windows Terminal候補",
                Self::Other => "対象外",
            }
        }
    }

    /// 前面であることと所有プロセスを照合した候補。生の識別子は表示しない。
    #[derive(Clone, Copy)]
    struct ForegroundWindow {
        handle: HWND,
        process_id: u32,
        app: ForegroundApp,
    }

    impl ForegroundWindow {
        /// 取得済みのウィンドウが、同じ所有プロセスで前面に残っているかを確認する。
        fn is_current(self) -> bool {
            // SAFETY: 得られたHWNDは比較とWin32の所有者照会にだけ使う。
            (unsafe { GetForegroundWindow() }) == self.handle
                && window_process_id(self.handle) == Some(self.process_id)
        }
    }

    /// 選択タブを比較する範囲を、確認済みの前面とOS通知の世代に限定する。
    #[derive(PartialEq, Eq)]
    struct TabWindow {
        handle: HWND,
        process_id: u32,
        generation: u64,
    }

    /// 前面と選択タブに対応する、診断内の比較にだけ使う識別子。
    struct TerminalSelection {
        window: TabWindow,
        tab: Vec<i32>,
        pane: Option<Vec<i32>>,
    }

    /// 診断に表示するタブとペインの状態。識別子は含まない。
    struct SelectionLabels {
        tab: &'static str,
        pane: &'static str,
    }

    impl SelectionLabels {
        /// タブとペインの両方が確認できないときの状態を作る。
        fn both(label: &'static str) -> Self {
            Self {
                tab: label,
                pane: label,
            }
        }
    }

    impl TerminalSelection {
        /// 同じ前面でタブを、さらに同じタブ内で入力ペインを前回の確認結果と比較する。
        fn labels(&self, previous: Option<&Self>) -> SelectionLabels {
            let previous = previous.filter(|last| last.window == self.window);
            let previous_pane = previous
                .filter(|last| last.tab == self.tab)
                .and_then(|last| last.pane.as_deref());
            SelectionLabels {
                tab: change_label(Some(&self.tab), previous.map(|last| last.tab.as_slice())),
                pane: change_label(self.pane.as_deref(), previous_pane),
            }
        }
    }

    /// 現在の識別子を確認できた場合だけ、その変化を表す表示を返す。
    fn change_label(current: Option<&[i32]>, previous: Option<&[i32]>) -> &'static str {
        match (current, previous) {
            (None, _) => "取得不可",
            (Some(_), None) => "初回確認",
            (Some(current), Some(previous)) if current == previous => "変化なし",
            (Some(_), Some(_)) => "切替",
        }
    }

    /// UI Automationと、連続する観測間だけ使うタブ・ペインの識別子を保持する。
    struct TabProbe {
        automation: TerminalTabs,
        previous: Option<TerminalSelection>,
    }

    impl TabProbe {
        /// UI Automationを初期化する。使えない場合は診断を開始しない。
        fn new() -> Result<Self, &'static str> {
            Ok(Self {
                automation: TerminalTabs::new()
                    .ok_or("Windows Terminalの選択タブの観測を開始できませんでした。")?,
                previous: None,
            })
        }

        /// 現在だけを取り直し、前回と比較した診断結果を返す。
        fn sample(
            &mut self,
            monitor: &LifecycleMonitor,
            window: Option<ForegroundWindow>,
        ) -> SelectionLabels {
            let previous = self.previous.take();
            let Some(window) = window else {
                return SelectionLabels::both("取得不可");
            };
            if !matches!(window.app, ForegroundApp::Terminal) {
                return SelectionLabels::both("対象外");
            }
            let Some(current) = self.observe(monitor, window) else {
                return SelectionLabels::both("取得不可");
            };
            let labels = current.labels(previous.as_ref());
            self.previous = Some(current);
            labels
        }

        /// 同じタブと前面がペイン照会の前後で確認できた結果だけを採用する。
        fn observe(
            &self,
            monitor: &LifecycleMonitor,
            window: ForegroundWindow,
        ) -> Option<TerminalSelection> {
            let before = monitor
                .snapshot()
                .filter(|state| !state.locked && !state.sleeping)?;
            if !window.is_current() {
                return None;
            }
            let tab = self
                .automation
                .selected_runtime_id(window.handle, window.process_id)?;
            let pane = self
                .automation
                .focused_pane_runtime_id(window.handle, window.process_id);
            let confirmed_tab = self
                .automation
                .selected_runtime_id(window.handle, window.process_id)?;
            if confirmed_tab != tab || !window.is_current() || monitor.snapshot() != Some(before) {
                return None;
            }
            Some(TerminalSelection {
                window: TabWindow {
                    handle: window.handle,
                    process_id: window.process_id,
                    generation: before.generation,
                },
                tab,
                pane,
            })
        }
    }

    /// 前面ウィンドウの所有者を調べ、パスを保持せず実行ファイル名の分類だけを使う。
    fn foreground_window() -> Option<ForegroundWindow> {
        // SAFETY: 戻り値を生ポインターとして参照せず、Win32 へのハンドルとしてのみ使う。
        let window = unsafe { GetForegroundWindow() };
        if window.is_null() {
            return None;
        }
        let process_id = window_process_id(window)?;
        // SAFETY: 取得のみの権限で開き、成功したハンドルの所有権を Rust 側で管理する。
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
        if process.is_null() {
            return None;
        }
        // SAFETY: OpenProcess が返した有効な新しいハンドルを一度だけ所有する。
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut executable = vec![0_u16; 32_768];
        let mut length = executable.len() as u32;
        // SAFETY: 有効なプロセスと、length が示す十分な長さの書き込み領域を渡す。
        if unsafe {
            QueryFullProcessImageNameW(
                process.as_raw_handle(),
                0,
                executable.as_mut_ptr(),
                &mut length,
            )
        } == 0
        {
            return None;
        }
        let basename = executable
            .get(..length as usize)?
            .rsplit(|unit| *unit == u16::from(b'\\'))
            .next()?;
        let name = String::from_utf16(basename).ok()?;
        let app = if name.eq_ignore_ascii_case("Code.exe")
            || name.eq_ignore_ascii_case("Code - Insiders.exe")
        {
            ForegroundApp::Code
        } else if name.eq_ignore_ascii_case("WindowsTerminal.exe") {
            ForegroundApp::Terminal
        } else {
            ForegroundApp::Other
        };
        let window = ForegroundWindow {
            handle: window,
            process_id,
            app,
        };
        window.is_current().then_some(window)
    }

    /// ウィンドウを所有するプロセスを照合できないときは、取得不能として扱う。
    fn window_process_id(window: HWND) -> Option<u32> {
        let mut process_id = 0;
        // SAFETY: プロセス ID の書き込み領域を渡す。古いハンドルは API の失敗として扱う。
        let thread_id = unsafe { GetWindowThreadProcessId(window, &mut process_id) };
        (thread_id != 0 && process_id != 0).then_some(process_id)
    }

    /// 現在の UTC 時刻とともに、定期観測や診断の状態を書き出す。
    fn write_line(message: Arguments<'_>) -> Result<(), &'static str> {
        write_line_at(SystemTime::now(), message)
    }

    /// 指定した時刻を UTC で添え、パイプでもすぐ読めるよう標準出力に書き出す。
    fn write_line_at(at: SystemTime, message: Arguments<'_>) -> Result<(), &'static str> {
        let received_at = at
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|time| i64::try_from(time.as_millis()).ok())
            .and_then(DateTime::from_timestamp_millis)
            .map_or_else(
                || "時刻不明".to_owned(),
                |time| time.to_rfc3339_opts(SecondsFormat::Millis, true),
            );
        let mut output = io::stdout().lock();
        writeln!(output, "{received_at}\t{message}")
            .and_then(|()| output.flush())
            .map_err(|_| OUTPUT_ERROR)
    }

    #[cfg(test)]
    mod tests {
        //! 識別子を比較する範囲と、観測が途切れた場合の表示を検証する。

        use super::*;

        /// 同じ試験用ウィンドウ内で、任意の世代・タブ・ペインを観測した状態を作る。
        fn selection(generation: u64, tab: i32, pane: Option<i32>) -> TerminalSelection {
            TerminalSelection {
                window: TabWindow {
                    handle: std::ptr::null_mut(),
                    process_id: 1,
                    generation,
                },
                tab: vec![tab],
                pane: pane.map(|id| vec![id]),
            }
        }

        /// 同じタブ内のペイン切替だけを検出し、取得不能や前面の変更をまたいで比較しない。
        #[test]
        fn compares_panes_only_with_continuous_tab_observations() {
            let first = selection(0, 1, Some(11));
            let next = selection(0, 1, Some(12));
            let labels = next.labels(Some(&first));
            assert_eq!((labels.tab, labels.pane), ("変化なし", "切替"));

            let no_focus = selection(0, 1, None);
            let labels = no_focus.labels(Some(&next));
            assert_eq!((labels.tab, labels.pane), ("変化なし", "取得不可"));
            let labels = next.labels(Some(&no_focus));
            assert_eq!((labels.tab, labels.pane), ("変化なし", "初回確認"));

            let new_tab = selection(0, 2, Some(13));
            let labels = new_tab.labels(Some(&next));
            assert_eq!((labels.tab, labels.pane), ("切替", "初回確認"));
            let labels = selection(1, 1, Some(12)).labels(Some(&next));
            assert_eq!((labels.tab, labels.pane), ("初回確認", "初回確認"));
        }
    }
}
