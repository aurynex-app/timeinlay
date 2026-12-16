//! Chromeの前面で確認した文書と操作を、診断DBまたは案件DBへ記録する。

#[path = "chrome_host/activity.rs"]
mod activity;
#[cfg(any(windows, target_os = "macos"))]
#[path = "chrome_host/catalog.rs"]
mod catalog;
#[cfg(target_os = "macos")]
#[path = "../macos_observer.rs"]
mod macos_observer;
#[cfg(any(target_os = "macos", test))]
#[path = "../macos_observer_protocol.rs"]
mod observer_protocol;
#[path = "chrome_host/protocol.rs"]
mod protocol;
#[path = "../window_input.rs"]
mod window_input;
#[cfg(windows)]
#[path = "chrome_host/windows.rs"]
mod windows;

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use activity::{WindowActivity, WindowInput};
#[cfg(target_os = "macos")]
use macos_observer::MacObserver as ChromeObserver;
use protocol::{Request, Response};
use timeinlay_prototype::storage::{GoogleDocument, GoogleDocumentService, Storage, Target};
use timeinlay_prototype::tracking::{Observation, Tracker};
#[cfg(windows)]
use windows::ChromeWindows as ChromeObserver;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(350);
const TRIAL_DURATION: Duration = Duration::from_secs(25);
const DOCUMENT_IDS: [&str; 2] = ["TimeInlay_Trial_Sheet_A", "TimeInlay_Trial_Sheet_B"];
const SAVE_ERROR: &str = "試験記録を保存できないため、Chrome診断を停止しました。";

/// 試験専用DBにつながる計測器と、最後に確認した登録済み文書を保持する。
struct TrialRecording {
    database: PathBuf,
    tracker: Tracker,
    documents: [GoogleDocument; 2],
    previous: Option<GoogleDocument>,
    activity: WindowActivity,
}

impl TrialRecording {
    /// 工程確認用の架空の文書A・Bだけを、専用のDBに登録する。
    fn new(directory: &Path) -> Result<Self, &'static str> {
        let [a, b] = DOCUMENT_IDS.map(|id| GoogleDocument::new(GoogleDocumentService::Sheets, id));
        let documents = [
            a.ok_or("試験用文書Aの識別子が正しくありません。")?,
            b.ok_or("試験用文書Bの識別子が正しくありません。")?,
        ];
        let database = directory.join("chrome-trial.sqlite3");
        let storage = Storage::open(&database).map_err(|_| SAVE_ERROR)?;
        let tracker = Tracker::new_with_google_documents(storage, documents.clone());
        Ok(Self {
            database,
            tracker,
            documents,
            previous: None,
            activity: WindowActivity::default(),
        })
    }

    /// 固定観測の試験では、同じ文書を確認できた範囲を記録する。
    fn observe_fixture(
        &mut self,
        at_utc_ms: i64,
        observation: Observation,
    ) -> Result<(), &'static str> {
        if !self.tracker.is_registered(&observation) {
            return self.invalidate();
        }
        let Observation::GoogleDocument(document) = &observation else {
            return self.invalidate();
        };
        if self.previous.as_ref() != Some(document) {
            self.invalidate()?;
        }
        self.tracker
            .observe(at_utc_ms, 0, &observation)
            .map_err(|_| SAVE_ERROR)?;
        self.previous = Some(document.clone());
        Ok(())
    }

    /// 観測が途切れた区間は、直前に保存できた時刻までを確定する。
    fn invalidate(&mut self) -> Result<(), &'static str> {
        self.activity
            .invalidate(&mut self.tracker)
            .map_err(|_| SAVE_ERROR)?;
        self.previous = None;
        Ok(())
    }

    /// 区間を閉じた後、一時DBの確定済み記録を読み、文書IDを含まない件数を返す。
    fn finish(mut self) -> Result<Request, &'static str> {
        self.invalidate()?;
        drop(self.tracker);
        let records = Storage::list(&self.database)
            .map_err(|_| "確定したChromeの試験記録を読み取れませんでした。")?;
        let [a, b] = self.documents.map(Target::GoogleDocument);
        Ok(Request::Result {
            a_records: records.iter().filter(|entry| entry.target == a).count(),
            b_records: records.iter().filter(|entry| entry.target == b).count(),
        })
    }
}

/// Chromeに返すか、切断に伴い返答を省くかを表す。
enum Completion {
    Report,
    Disconnected,
    #[cfg(any(windows, target_os = "macos"))]
    StartCatalog {
        wait_for_desktop: bool,
    },
}

/// 接続中のChromeから受けた応答と、照会を打ち切る通知を一つの経路に集める。
enum Incoming {
    Browser(Response),
    BrowserClosed,
    InvalidMessage,
    #[cfg(any(windows, target_os = "macos"))]
    WindowChanged,
}

impl Incoming {
    /// 照会の結果を失効させる通知は、キューへの格納を待つ前に世代を進める。
    fn invalidate_observation(&self, changes: &AtomicU64) {
        match self {
            Self::Browser(
                Response::Invalidated {} | Response::Stop {} | Response::StartCatalog { .. },
            )
            | Self::BrowserClosed
            | Self::InvalidMessage => {
                changes.fetch_add(1, Ordering::AcqRel);
            }
            #[cfg(any(windows, target_os = "macos"))]
            Self::WindowChanged => {
                changes.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
    }
}

/// OSでブラウザーの前面と入力を同時に確認する。固定観測の試験ではこの照会自体を使わない。
type WindowSampler<'a> = dyn FnMut() -> Result<Option<WindowInput>, &'static str> + 'a;

/// 試運転全体を単調時計で進め、照会番号と期限が一致する応答だけをSQLiteに送る。
fn run_trial(
    recording: &mut TrialRecording,
    responses: &Receiver<Incoming>,
    output: &mut impl Write,
    started_at_utc_ms: i64,
    mut window: Option<&mut WindowSampler<'_>>,
    changes: &AtomicU64,
) -> Result<Completion, &'static str> {
    let started = Instant::now();
    let end = started + TRIAL_DURATION;
    let mut sequence = 0;
    while Instant::now() < end {
        let requested = Instant::now();
        let reply_deadline = (requested + REPLY_TIMEOUT).min(end);
        let next_sample = (requested + SAMPLE_INTERVAL).min(end);
        let generation = changes.load(Ordering::Acquire);
        let before = match window.as_deref_mut() {
            Some(sample) => sample()?,
            None => None,
        };
        if window.is_some() && before.is_none() {
            recording.invalidate()?;
        }
        sequence += 1;
        if protocol::write_request(output, &Request::Sample { sequence }).is_err() {
            return Ok(Completion::Disconnected);
        }
        let mut pending = true;
        #[cfg(any(windows, target_os = "macos"))]
        let mut allow_catalog_start = sequence == 1 && window.is_some();
        while Instant::now() < next_sample {
            let deadline = if pending { reply_deadline } else { next_sample };
            let remaining = deadline.saturating_duration_since(Instant::now());
            match responses.recv_timeout(remaining) {
                #[cfg(any(windows, target_os = "macos"))]
                Ok(Incoming::WindowChanged) => {
                    recording.invalidate()?;
                    pending = false;
                }
                Ok(Incoming::Browser(Response::Invalidated {})) => {
                    recording.invalidate()?;
                    pending = false;
                }
                Ok(Incoming::Browser(Response::Stop {})) => return Ok(Completion::Report),
                Ok(Incoming::Browser(Response::StartCatalog { wait_for_desktop })) => {
                    #[cfg(any(windows, target_os = "macos"))]
                    if allow_catalog_start && Instant::now() < reply_deadline {
                        return Ok(Completion::StartCatalog { wait_for_desktop });
                    }
                    let _ = wait_for_desktop;
                    return Err("この接続ではChromeの案件計測を開始できません。");
                }
                Ok(Incoming::Browser(response)) => {
                    let observed = Instant::now();
                    if pending && observed < reply_deadline {
                        if let Some(observation) = observation_for(response, sequence)? {
                            #[cfg(any(windows, target_os = "macos"))]
                            {
                                allow_catalog_start = false;
                            }
                            if let Some(sample) = window.as_deref_mut() {
                                let after = if before.is_some() { sample()? } else { None };
                                let confirmed = Instant::now();
                                if confirmed < reply_deadline
                                    && generation == changes.load(Ordering::Acquire)
                                {
                                    let elapsed_ms =
                                        confirmed.duration_since(started).as_millis() as i64;
                                    recording
                                        .activity
                                        .confirm(
                                            &mut recording.tracker,
                                            started_at_utc_ms + elapsed_ms,
                                            confirmed,
                                            before,
                                            after,
                                            observation,
                                        )
                                        .map_err(|_| SAVE_ERROR)?;
                                } else {
                                    recording.invalidate()?;
                                }
                            } else {
                                let elapsed_ms =
                                    observed.duration_since(started).as_millis() as i64;
                                recording
                                    .observe_fixture(started_at_utc_ms + elapsed_ms, observation)?;
                            }
                            pending = false;
                        }
                    } else if pending {
                        recording.invalidate()?;
                        pending = false;
                    }
                }
                Ok(Incoming::InvalidMessage) => {
                    return Err("Chrome拡張の試験メッセージを確認できませんでした。");
                }
                Ok(Incoming::BrowserClosed) | Err(RecvTimeoutError::Disconnected) => {
                    return Ok(Completion::Disconnected);
                }
                Err(RecvTimeoutError::Timeout) if pending => {
                    recording.invalidate()?;
                    pending = false;
                }
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        if pending {
            recording.invalidate()?;
        }
    }
    Ok(Completion::Report)
}

/// 現在の照会に対応する応答だけを計測で使える観測に変換する。
fn observation_for(response: Response, sequence: u64) -> Result<Option<Observation>, &'static str> {
    match response {
        Response::Document {
            sequence: reply,
            service,
            document_id,
        } if reply == sequence => {
            let document = GoogleDocumentService::from_code(&service)
                .and_then(|kind| GoogleDocument::new(kind, document_id))
                .ok_or("Chrome拡張の文書識別子を確認できませんでした。")?;
            Ok(Some(Observation::GoogleDocument(document)))
        }
        Response::Outside { sequence: reply } if reply == sequence => {
            Ok(Some(Observation::Outside))
        }
        Response::Unavailable { sequence: reply } if reply == sequence => {
            Ok(Some(Observation::Unavailable))
        }
        _ => Ok(None),
    }
}

/// Chromeが渡した拡張機能のオリジンの形式を確認する。接続の許可はホストマニフェストで行う。
fn valid_extension_origin(origin: &str) -> bool {
    let Some(id) = origin.strip_prefix("chrome-extension://") else {
        return false;
    };
    let id = id.strip_suffix('/').unwrap_or(id);
    id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

/// 標準入力を別スレッドで読み、監視側の送信経路が残っていてもEOFを計測側に通知する。
fn start_reader(
    sender: SyncSender<Incoming>,
    catalog_mode: Arc<AtomicBool>,
    changes: Arc<AtomicU64>,
) -> Result<(), &'static str> {
    std::thread::Builder::new()
        .spawn(move || {
            let mut input = io::stdin().lock();
            loop {
                let message = match protocol::read_response(&mut input, &catalog_mode) {
                    Ok(Some(response)) => Incoming::Browser(response),
                    Ok(None) => Incoming::BrowserClosed,
                    Err(_) => Incoming::InvalidMessage,
                };
                let finished = !matches!(message, Incoming::Browser(_));
                message.invalidate_observation(&changes);
                if sender.send(message).is_err() || finished {
                    break;
                }
            }
        })
        .map(|_| ())
        .map_err(|_| "Chromeからの応答を読み取る処理を開始できませんでした。")
}

/// UTCの起点を取得し、以後の経過には単調時計を使う。
fn utc_millis() -> Result<i64, &'static str> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .ok_or("Chromeの計測開始時刻を取得できませんでした。")
}

/// ブラウザーから起動された接続にだけ、一時DBを割り当てて照会を開始する。
fn run() -> Result<(), &'static str> {
    let mut arguments = env::args_os().skip(1);
    if !arguments
        .next()
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(valid_extension_origin)
    {
        return Err("ChromeのTimeInlay文書診断から試験を開始してください。");
    }

    let (sender, responses) = mpsc::sync_channel(8);
    let changes = Arc::new(AtomicU64::new(0));
    #[cfg(any(windows, target_os = "macos"))]
    let mut observer = if arguments.any(|arg| arg == "--observation-fixture") {
        None
    } else {
        let events = sender.clone();
        let changes = Arc::clone(&changes);
        let on_change = move || {
            let message = Incoming::WindowChanged;
            message.invalidate_observation(&changes);
            let _ = events.try_send(message);
        };
        #[cfg(windows)]
        let observer = ChromeObserver::new(on_change)?;
        #[cfg(target_os = "macos")]
        let observer = ChromeObserver::new(
            macos_observer::caller_pid().ok_or("Chromeの起動元プロセスを確認できませんでした。")?,
            "com.google.Chrome",
            on_change,
        )?;
        Some(observer)
    };
    #[cfg(any(windows, target_os = "macos"))]
    let mut sampler = observer.as_mut().map(|observer| move || observer.sample());
    #[cfg(any(windows, target_os = "macos"))]
    let sampler = sampler
        .as_mut()
        .map(|sample| sample as &mut WindowSampler<'_>);
    #[cfg(not(any(windows, target_os = "macos")))]
    let sampler = None;

    let directory = tempfile::tempdir().map_err(|_| "試験用フォルダーを作成できませんでした。")?;
    let mut recording = TrialRecording::new(directory.path())?;
    let started_at_utc_ms = utc_millis()?;

    let catalog_mode = Arc::new(AtomicBool::new(false));
    start_reader(sender, Arc::clone(&catalog_mode), Arc::clone(&changes))?;
    let mut output = io::stdout().lock();
    let completion = run_trial(
        &mut recording,
        &responses,
        &mut output,
        started_at_utc_ms,
        sampler,
        &changes,
    );
    #[cfg(any(windows, target_os = "macos"))]
    if let Ok(Completion::StartCatalog { wait_for_desktop }) = completion {
        drop(recording);
        drop(directory);
        let observer = observer
            .as_mut()
            .ok_or("Chromeの観測を開始できませんでした。")?;
        #[cfg(target_os = "macos")]
        observer.require_catalog_safety()?;
        catalog_mode.store(true, Ordering::Release);
        return catalog::record(observer, &responses, &mut output, wait_for_desktop, changes);
    }
    let result = recording.finish()?;
    if matches!(completion?, Completion::Report) {
        protocol::write_request(&mut output, &result)
            .map_err(|_| "Chromeへ試験結果を返せませんでした。")?;
    }
    Ok(())
}

/// 標準出力をプロトコル専用にし、失敗時は定型の日本語だけを標準エラーへ出す。
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    //! 固定時刻で、切替前の試験区間が最後の確認時刻で終わることを検証する。

    use super::*;

    /// 固定時刻から、同じ前面で最後の入力が起きてからの経過を組み立てる。
    fn window_input(
        at_utc_ms: i64,
        sampled_at: Instant,
        generation: u64,
        last_input_ms: u32,
    ) -> Option<WindowInput> {
        Some(WindowInput {
            window_id: 1,
            generation,
            tick: last_input_ms,
            age_ms: at_utc_ms as u32 - last_input_ms,
            sampled_at,
        })
    }

    /// Chrome拡張のオリジンを受け付け、同じIDが含まれるパスや別スキームは除外する。
    #[test]
    fn accepts_only_extension_origins() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert!(valid_extension_origin(&format!("chrome-extension://{id}/")));
        assert!(valid_extension_origin(&format!("chrome-extension://{id}")));
        assert!(!valid_extension_origin(&format!(
            "chrome-extension://{id}/other"
        )));
        assert!(!valid_extension_origin(&format!("https://{id}/")));
    }

    /// 最初の照会中のOS通知で観測が失効した場合も、案件開始の制御メッセージを受理する。
    #[cfg(windows)]
    #[test]
    fn first_catalog_handshake_survives_window_change() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut trial = TrialRecording::new(directory.path())?;
        let (sender, responses) = mpsc::sync_channel(2);
        sender
            .send(Incoming::WindowChanged)
            .map_err(|_| "試験用通知を送れませんでした。")?;
        sender
            .send(Incoming::Browser(Response::StartCatalog {
                wait_for_desktop: false,
            }))
            .map_err(|_| "試験用通知を送れませんでした。")?;
        let mut output = Vec::new();
        let mut observer = || Ok(None);
        assert!(matches!(
            run_trial(
                &mut trial,
                &responses,
                &mut output,
                1_000,
                Some(&mut observer),
                &AtomicU64::new(0),
            )?,
            Completion::StartCatalog {
                wait_for_desktop: false
            }
        ));
        assert_eq!(&output[4..], br#"{"kind":"sample","sequence":1}"#);
        Ok(())
    }

    /// 同じIDはひとつの区間にし、別ID・未登録・確認不能との間に架空の時間を足さない。
    #[test]
    fn records_only_confirmed_ranges() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut recording = TrialRecording::new(directory.path())?;
        let database = recording.database.clone();
        let [a, b] = recording.documents.clone();
        let unregistered = GoogleDocument::new(GoogleDocumentService::Docs, DOCUMENT_IDS[0])
            .ok_or("試験用の異なる種別を作れませんでした。")?;

        recording.observe_fixture(1_000, Observation::GoogleDocument(a.clone()))?;
        recording.observe_fixture(2_100, Observation::GoogleDocument(a.clone()))?;
        recording.observe_fixture(3_000, Observation::GoogleDocument(b.clone()))?;
        recording.observe_fixture(4_100, Observation::GoogleDocument(b.clone()))?;
        recording.observe_fixture(5_000, Observation::Unavailable)?;
        recording.observe_fixture(6_000, Observation::GoogleDocument(unregistered))?;
        assert!(matches!(
            recording.finish()?,
            Request::Result {
                a_records: 1,
                b_records: 1
            },
        ));

        let entries = Storage::list(&database)?;
        assert_ne!(entries[0].id, entries[1].id);
        let ranges: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.target, entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(
            ranges,
            [
                (Target::GoogleDocument(a), 1_000, 2_100),
                (Target::GoogleDocument(b), 3_000, 4_100),
            ]
        );
        Ok(())
    }

    /// 照会中のOS世代変更を棄却し、解除時の入力や照会より後の入力を開始に使わない。
    #[test]
    fn activity_waits_for_new_input_on_each_side_of_resume()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut recording = TrialRecording::new(directory.path())?;
        let document = recording.documents[0].clone();
        for (at, before_generation, after_generation, first_input, last_input) in [
            (1_000, 1, 1, 920, 920),
            (1_500, 1, 1, 920, 1_450),
            (2_000, 1, 1, 1_450, 1_450),
            (2_500, 1, 1, 2_470, 2_470),
            (3_600, 1, 1, 2_470, 2_470),
            (4_000, 1, 2, 3_980, 3_990),
            (4_500, 3, 3, 4_450, 4_450),
            (5_000, 3, 3, 4_450, 4_450),
            (5_500, 3, 3, 5_475, 5_475),
            (6_600, 3, 3, 5_475, 5_475),
        ] {
            let confirmed_at = Instant::now();
            recording.activity.confirm(
                &mut recording.tracker,
                at,
                confirmed_at,
                window_input(at, confirmed_at, before_generation, first_input),
                window_input(at, confirmed_at, after_generation, last_input),
                Observation::GoogleDocument(document.clone()),
            )?;
        }
        let database = recording.database.clone();
        recording.finish()?;
        let ranges: Vec<_> = Storage::list(&database)?
            .into_iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(ranges, [(2_500, 3_600), (5_500, 6_600)]);
        Ok(())
    }

    /// 無操作の区間を延ばさず、別文書の最初の照合後に新しい入力を待つ。
    #[test]
    fn activity_closes_idle_and_document_gaps() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut recording = TrialRecording::new(directory.path())?;
        let [a, b] = recording.documents.clone();
        for (at, last_input, document) in [
            (1_000, 950, &a),
            (1_500, 1_450, &a),
            (2_500, 1_450, &a),
            (3_500, 1_450, &a),
            (4_500, 1_450, &a),
            (5_500, 1_450, &a),
            (6_450, 1_450, &a),
            (6_950, 6_900, &b),
            (7_450, 6_900, &b),
            (7_950, 7_910, &b),
            (9_050, 7_910, &b),
        ] {
            let confirmed_at = Instant::now();
            let sample = window_input(at, confirmed_at, 7, last_input);
            recording.activity.confirm(
                &mut recording.tracker,
                at,
                confirmed_at,
                sample,
                sample,
                Observation::GoogleDocument(document.clone()),
            )?;
        }
        let database = recording.database.clone();
        recording.finish()?;
        let ranges: Vec<_> = Storage::list(&database)?
            .into_iter()
            .map(|entry| (entry.target, entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(
            ranges,
            [
                (Target::GoogleDocument(a), 1_500, 5_500),
                (Target::GoogleDocument(b), 7_950, 9_050),
            ]
        );
        Ok(())
    }
}
