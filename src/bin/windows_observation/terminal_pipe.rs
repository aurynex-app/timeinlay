//! PowerShellの接続元を照合し、診断と案件計測の照会をローカルの名前付きパイプで交換する。

use std::ffi::OsString;
use std::fs::canonicalize;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use timeinlay_prototype::recordings::TerminalSessionKey;
use windows::core::GUID;
use windows_sys::Win32::Foundation::{
    ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeClientSessionId,
    PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PeekNamedPipe,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};

const CHALLENGE_BYTES: usize = 32;
const RESPONSE_BYTES: usize = CHALLENGE_BYTES + 1;
const CATALOG_HEADER_BYTES: usize = CHALLENGE_BYTES + 3;
const CATALOG_PATH_BYTES: usize = 8_192;
const CATALOG_SESSION_OFFSET: usize = CATALOG_HEADER_BYTES + CATALOG_PATH_BYTES;
const CATALOG_BYTES: usize = CATALOG_SESSION_OFFSET + 32;
const PIPE_BUFFER_BYTES: u32 = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

const CONNECT_ERROR: &str = "試験用の PowerShell との接続を確認できませんでした。";
const RESPONSE_ERROR: &str = "試験用の PowerShell から今回の照会への応答を確認できませんでした。";

/// PowerShell が確認した試験フォルダーとの関係。パスそのものは受け取らない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocationCode {
    A,
    B,
    Outside,
    Unknown,
}

/// 照合できたシェルの作業場所と、場所だけを確認できない場合を区別する。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CatalogLocation {
    Paired,
    Directory(PathBuf),
    Unknown,
    Unavailable,
}

/// 同じランスペースの確認値のみを、現在の照会で証明された作業場所と組み合わせる。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CatalogReply {
    pub(super) location: CatalogLocation,
    pub(super) session_key: TerminalSessionKey,
}

/// ペインの組み合わせ確認と、組み合わせ確認済みのシェルへの作業場所照会。
#[derive(Clone, Copy)]
pub(super) enum CatalogRequest {
    Pair,
    Location,
}

/// Windows が返した接続元のプロセスと、再利用を防ぐために保持する生存確認用ハンドル。
struct PipePeer {
    process_id: u32,
    session_id: u32,
    process: OwnedHandle,
}

/// 照会結果と、期限を過ぎた応答がまだ受信待ちかどうかを保持する。
enum Exchange {
    Confirmed(String, LocationCode),
    Expired(String),
    Discarded,
}

/// 一度だけ接続し、切断や想定外の応答が起きたら再利用しない試験用パイプ。
pub(super) struct TerminalPipe {
    name: String,
    handle: Option<OwnedHandle>,
    peer: Option<PipePeer>,
    expired_challenge: Option<String>,
}

impl TerminalPipe {
    /// 識別子の衝突とリモート接続を拒むローカルの双方向パイプを開く。
    pub(super) fn new() -> Result<Self, &'static str> {
        let name = format!("TimeInlayPipe-{}", new_challenge()?);
        Self::create(name, true, 1, PIPE_BUFFER_BYTES)
    }

    /// 案件計測には実行ごとに異なる接続先を割り当てる。
    pub(super) fn catalog_name() -> Result<String, &'static str> {
        Ok(format!("TimeInlayCatalog-{}", new_challenge()?))
    }

    /// 一つの接続先に、明示操作した複数のシェルを受け入れる。
    pub(super) fn catalog_listener(
        name: &str,
        first: bool,
        capacity: u32,
    ) -> Result<Self, &'static str> {
        Self::create(name.to_owned(), first, capacity, CATALOG_BYTES as u32)
    }

    /// ローカル接続に限定し、要求と応答が収まるパイプを開く。
    fn create(
        name: String,
        first: bool,
        capacity: u32,
        buffer_bytes: u32,
    ) -> Result<Self, &'static str> {
        let path: Vec<u16> = format!(r"\\.\pipe\{name}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: 終端済みのパイプ名を渡す。既定のアクセス制御を使い、ハンドルは継承させない。
        let raw = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX
                    | if first {
                        FILE_FLAG_FIRST_PIPE_INSTANCE
                    } else {
                        0
                    },
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                capacity,
                buffer_bytes,
                buffer_bytes,
                0,
                null(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err("PowerShellとの接続用パイプを作成できませんでした。");
        }
        // SAFETY: 作成に成功したパイプのハンドルを一度だけ所有する。
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self {
            name,
            handle: Some(handle),
            peer: None,
            expired_challenge: None,
        })
    }

    /// 試験用シェルに渡す接続先の識別子を返す。
    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// 接続を待ち、同じ Windows セッションの指定実行ファイルであることを確認する。
    pub(super) fn connect(&mut self, expected_executable: &Path) -> Result<(), &'static str> {
        if self.peer.is_some() {
            return Err(CONNECT_ERROR);
        }
        let result = self.confirm_connection(expected_executable);
        match result {
            Some(peer) => {
                self.peer = Some(peer);
                Ok(())
            }
            None => {
                self.disconnect();
                Err(CONNECT_ERROR)
            }
        }
    }

    /// 接続後の実行ファイルを OS が返したパスで照合し、対象プロセスを保持する。
    fn confirm_connection(&self, expected_executable: &Path) -> Option<PipePeer> {
        let pipe = self.handle.as_ref()?.as_raw_handle();
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            if !connection_waits(pipe).ok()? {
                break;
            }
            if !wait_for_next_poll(deadline) {
                return None;
            }
        }
        verify_peer(pipe, expected_executable)
    }

    /// 既存シェルの初回接続を、他のペインの照会を止めずに確認する。
    pub(super) fn poll_connection(
        &mut self,
        expected_executable: &Path,
    ) -> Result<bool, &'static str> {
        let pipe = self.handle.as_ref().ok_or(CONNECT_ERROR)?.as_raw_handle();
        if connection_waits(pipe)? {
            return Ok(false);
        }
        self.peer = Some(verify_peer(pipe, expected_executable).ok_or(CONNECT_ERROR)?);
        Ok(true)
    }

    /// 案件計測用の照会を送る。応答が届くまで他のシェルを照会できる。
    pub(super) fn begin_catalog_sample(
        &self,
        request: CatalogRequest,
    ) -> Result<String, &'static str> {
        let pipe = self.current_pipe().ok_or(RESPONSE_ERROR)?;
        let kind = match request {
            CatalogRequest::Pair => b'f',
            CatalogRequest::Location => b'l',
        };
        send_challenge(pipe, Some(kind))
    }

    /// 応答を受け取り、照会値・場所の区分・パスの長さと形式を確認する。
    pub(super) fn read_catalog_sample(
        &self,
        challenge: &str,
        request: CatalogRequest,
    ) -> Result<Option<CatalogReply>, &'static str> {
        let Some(response) = self.read_frame::<CATALOG_BYTES>()? else {
            return Ok(None);
        };
        catalog_location(challenge, request, &response)
            .map(Some)
            .ok_or(RESPONSE_ERROR)
    }

    /// 同じ接続元がまだ生存し、未処理の応答がないことを確認する。
    pub(super) fn peer_is_current(&self) -> bool {
        self.current_pipe().and_then(pending_bytes) == Some(0)
    }

    /// 受信待ちのデータがあっても、同じシェルとの接続が有効であることを確認する。
    pub(super) fn live_peer_is_current(&self) -> bool {
        self.current_pipe().and_then(pending_bytes).is_some()
    }

    /// 生存中の接続元と同じ PID・セッションを持つハンドルだけを返す。
    fn current_pipe(&self) -> Option<HANDLE> {
        let (Some(handle), Some(peer)) = (&self.handle, &self.peer) else {
            return None;
        };
        let pipe = handle.as_raw_handle();
        // SAFETY: 保持しているプロセスハンドルで、待機せず生存だけを照会する。
        let alive = unsafe { WaitForSingleObject(peer.process.as_raw_handle(), 0) } == WAIT_TIMEOUT;
        (alive && connected_peer(pipe) == Some((peer.process_id, peer.session_id))).then_some(pipe)
    }

    /// 指定の照会に対する応答がすべて届いた場合だけ、長さ・内容・接続元を照合する。
    fn read_response(&self, challenge: &str) -> Result<Option<LocationCode>, &'static str> {
        let Some(response) = self.read_frame::<RESPONSE_BYTES>()? else {
            return Ok(None);
        };
        response_code(challenge, &response)
            .map(Some)
            .ok_or(RESPONSE_ERROR)
    }

    /// 固定長の応答がすべて到着した場合にだけ、一つの照会への応答を読み取る。
    fn read_frame<const LENGTH: usize>(&self) -> Result<Option<[u8; LENGTH]>, &'static str> {
        let pipe = self.current_pipe().ok_or(RESPONSE_ERROR)?;
        match pending_bytes(pipe).ok_or(RESPONSE_ERROR)? as usize {
            available if available < LENGTH => return Ok(None),
            available if available == LENGTH => {}
            _ => return Err(RESPONSE_ERROR),
        }
        let mut response = [0_u8; LENGTH];
        let mut read = 0;
        // SAFETY: 読み込む長さの書き込み領域を渡す。非ブロッキングなので接続断でも戻る。
        let success = unsafe {
            ReadFile(
                pipe,
                response.as_mut_ptr(),
                LENGTH as u32,
                &mut read,
                null_mut(),
            )
        };
        if success == 0 || read != LENGTH as u32 || !self.peer_is_current() {
            return Err(RESPONSE_ERROR);
        }
        Ok(Some(response))
    }

    /// 接続とプロセスハンドルを閉じ、以後の照会で使えないようにする。
    pub(super) fn disconnect(&mut self) {
        self.handle = None;
        self.peer = None;
        self.expired_challenge = None;
    }

    /// 新しい識別子を送り、同じ識別子が入った今回の場所区分を期限内に受け取る。
    pub(super) fn request(&mut self) -> Result<(String, LocationCode), &'static str> {
        if self.expired_challenge.is_none() {
            match self.exchange() {
                Ok(Exchange::Confirmed(challenge, code)) => return Ok((challenge, code)),
                Ok(Exchange::Expired(_) | Exchange::Discarded) => {}
                Err(error) => {
                    self.disconnect();
                    return Err(error);
                }
            }
        }
        self.disconnect();
        Err(RESPONSE_ERROR)
    }

    /// 期限を過ぎた応答は捨て、シェルが応答できるようになったら新しい照会を送る。
    pub(super) fn live_request(&mut self) -> Result<Option<(String, LocationCode)>, &'static str> {
        let response = self.exchange_live();
        if response.is_err() {
            self.disconnect();
        }
        response
    }

    /// 一度に一つだけ照会を保留し、前の応答が届くまで追加送信しない。
    fn exchange_live(&mut self) -> Result<Option<(String, LocationCode)>, &'static str> {
        if let Some(challenge) = &self.expired_challenge {
            if self.read_response(challenge)?.is_none() {
                return Ok(None);
            }
            self.expired_challenge = None;
        }

        match self.exchange()? {
            Exchange::Confirmed(challenge, code) => Ok(Some((challenge, code))),
            Exchange::Expired(challenge) => {
                self.expired_challenge = Some(challenge);
                Ok(None)
            }
            Exchange::Discarded => Ok(None),
        }
    }

    /// 固定長の照会を送り、受信と確認が期限内に済んだ応答だけを返す。
    fn exchange(&self) -> Result<Exchange, &'static str> {
        let pipe = self.current_pipe().ok_or(RESPONSE_ERROR)?;
        let challenge = send_challenge(pipe, None)?;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(code) = self.read_response(&challenge)? {
                return Ok(if Instant::now() < deadline {
                    Exchange::Confirmed(challenge, code)
                } else {
                    Exchange::Discarded
                });
            }
            if !wait_for_next_poll(deadline) {
                break;
            }
        }
        Ok(Exchange::Expired(challenge))
    }
}

/// 非ブロッキングパイプで、接続待ちか接続完了かを確認する。
fn connection_waits(pipe: HANDLE) -> Result<bool, &'static str> {
    // SAFETY: PIPE_NOWAITで開いたパイプを同期指定で照会する。
    if unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0 {
        // 最初の成功では待受けが始まる。クライアントの到着はERROR_PIPE_CONNECTEDで確認する。
        return Ok(true);
    }
    // SAFETY: 直前のConnectNamedPipeのエラーだけを読む。
    match unsafe { GetLastError() } {
        ERROR_PIPE_CONNECTED => Ok(false),
        ERROR_PIPE_LISTENING => Ok(true),
        _ => Err(CONNECT_ERROR),
    }
}

/// 接続後の実行ファイルをOSが返したパスで照合し、対象プロセスを保持する。
fn verify_peer(pipe: HANDLE, expected_executable: &Path) -> Option<PipePeer> {
    let (process_id, session_id) = connected_peer(pipe)?;
    let mut own_session_id = 0;
    // SAFETY: 現在のプロセスのセッション ID を、書き込み用の領域に取得する。
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut own_session_id) } == 0
        || session_id != own_session_id
    {
        return None;
    }
    // SAFETY: 実行中のパス照会と生存確認に必要な権限だけで接続元を開く。
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            process_id,
        )
    };
    if raw.is_null() {
        return None;
    }
    // SAFETY: 開くことができた接続元のプロセスハンドルを一度だけ所有する。
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let observed = canonicalize(process_image(&process)?).ok()?;
    let expected = canonicalize(expected_executable).ok()?;
    // SAFETY: プロセス終了を待たず、現在生存しているかだけを確認する。
    let alive = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_TIMEOUT;
    (alive
        && observed.as_os_str() == expected.as_os_str()
        && connected_peer(pipe) == Some((process_id, session_id))
        && pending_bytes(pipe) == Some(0))
    .then_some(PipePeer {
        process_id,
        session_id,
        process,
    })
}

/// 受信待ちがない接続に一度限りの照会を送る。
fn send_challenge(pipe: HANDLE, kind: Option<u8>) -> Result<String, &'static str> {
    if pending_bytes(pipe) != Some(0) {
        return Err(RESPONSE_ERROR);
    }
    let challenge = new_challenge()?;
    let mut request = [0; CHALLENGE_BYTES + 1];
    let offset = usize::from(kind.is_some());
    request[0] = kind.unwrap_or_default();
    request[offset..offset + CHALLENGE_BYTES].copy_from_slice(challenge.as_bytes());
    let request = &request[..offset + CHALLENGE_BYTES];
    let mut written = 0;
    // SAFETY: パイプは非ブロッキングであり、指定した長さだけ有効なバッファーを渡す。
    let success = unsafe {
        WriteFile(
            pipe,
            request.as_ptr(),
            request.len() as u32,
            &mut written,
            null_mut(),
        )
    };
    if success == 0 || written != request.len() as u32 {
        return Err(RESPONSE_ERROR);
    }
    Ok(challenge)
}

/// UTF-8の場所が収まる一つの固定長応答を検査し、余分な内容を棄却する。
fn catalog_location(
    challenge: &str,
    request: CatalogRequest,
    response: &[u8; CATALOG_BYTES],
) -> Option<CatalogReply> {
    if response[..CHALLENGE_BYTES] != *challenge.as_bytes() {
        return None;
    }
    let length = u16::from_le_bytes([response[33], response[34]]) as usize;
    let session_field = std::str::from_utf8(&response[CATALOG_SESSION_OFFSET..]).ok()?;
    let session_key = TerminalSessionKey::parse(session_field)?;
    let path_field = &response[CATALOG_HEADER_BYTES..CATALOG_SESSION_OFFSET];
    if path_field.get(length..)?.iter().any(|&byte| byte != 0) {
        return None;
    }
    let location = match (request, response[CHALLENGE_BYTES], length) {
        (CatalogRequest::Pair, b'f', 0) => Some(CatalogLocation::Paired),
        (CatalogRequest::Location, b'u', 0) => Some(CatalogLocation::Unknown),
        (CatalogRequest::Location, b'n', 0) => Some(CatalogLocation::Unavailable),
        (CatalogRequest::Location, b'p', 1..) => {
            let path = std::str::from_utf8(&path_field[..length]).ok()?;
            Some(
                if timeinlay_prototype::target_rules::validate_local_path(path) {
                    CatalogLocation::Directory(PathBuf::from(path))
                } else {
                    CatalogLocation::Unavailable
                },
            )
        }
        _ => None,
    }?;
    Some(CatalogReply {
        location,
        session_key,
    })
}

/// Windows が返すパイプのクライアント PID とセッション ID を照会する。
fn connected_peer(pipe: HANDLE) -> Option<(u32, u32)> {
    let mut process_id = 0;
    let mut session_id = 0;
    // SAFETY: 所有するパイプのハンドルと、それぞれの結果を書き込める領域を渡す。
    let valid = unsafe {
        GetNamedPipeClientProcessId(pipe, &mut process_id) != 0
            && GetNamedPipeClientSessionId(pipe, &mut session_id) != 0
    };
    (valid && process_id != 0).then_some((process_id, session_id))
}

/// 受信済みのバイト数だけを取得し、データの読み取り位置は変更しない。
fn pending_bytes(pipe: HANDLE) -> Option<u32> {
    let mut available = 0;
    // SAFETY: 最後まで受信済みのデータ量だけを問い合わせる。コピー先を渡さない。
    let valid =
        unsafe { PeekNamedPipe(pipe, null_mut(), 0, null_mut(), &mut available, null_mut()) };
    (valid != 0).then_some(available)
}

/// Windows が持つプロセスの実行ファイル名を、ローカルで照合するためだけに取得する。
fn process_image(process: &OwnedHandle) -> Option<PathBuf> {
    let mut buffer = vec![0_u16; 32_768];
    let mut length = buffer.len() as u32;
    // SAFETY: プロセスのハンドルと、指定した長さの UTF-16 書き込み領域を渡す。
    let valid = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut length)
    };
    if valid == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(
        buffer.get(..length as usize)?,
    )))
}

/// 接続先や今回の照会に使う、新しい 32 桁の ASCII 識別子を生成する。
fn new_challenge() -> Result<String, &'static str> {
    GUID::new()
        .map(|id| format!("{:032x}", id.to_u128()))
        .map_err(|_| "試験用の照会識別子を生成できませんでした。")
}

/// 指定の期限を越えない範囲で短時間待ち、次のポーリングが可能か返す。
fn wait_for_next_poll(deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    thread::sleep(POLL_INTERVAL.min(remaining));
    Instant::now() < deadline
}

/// 今回の照会と一致し、決められた区分だけを含む固定長応答を解釈する。
fn response_code(challenge: &str, response: &[u8; RESPONSE_BYTES]) -> Option<LocationCode> {
    if response[..CHALLENGE_BYTES] != *challenge.as_bytes() {
        return None;
    }
    match response[CHALLENGE_BYTES] {
        b'a' => Some(LocationCode::A),
        b'b' => Some(LocationCode::B),
        b'o' => Some(LocationCode::Outside),
        b'u' => Some(LocationCode::Unknown),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    //! Windows の実際のパイプで、前回の応答を再利用しないことを検証する。

    use super::*;
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::sync::mpsc;

    /// 案件モードで、同じ待受け名に二つのシェルが同時に接続できる。
    #[test]
    fn catalog_accepts_multiple_pipe_instances() -> Result<(), Box<dyn std::error::Error>> {
        let name = TerminalPipe::catalog_name()?;
        let path = format!(r"\\.\pipe\{name}");
        let executable = std::env::current_exe()?;
        let mut first = TerminalPipe::catalog_listener(&name, true, 2)?;
        assert!(!first.poll_connection(&executable)?);
        let peer_a = OpenOptions::new().read(true).write(true).open(&path)?;
        assert!(first.poll_connection(&executable)?);
        let mut second = TerminalPipe::catalog_listener(&name, false, 2)?;
        let peer_b = OpenOptions::new().read(true).write(true).open(&path)?;
        assert!(second.poll_connection(&executable)?);
        assert!(first.peer_is_current());
        drop(peer_b);
        assert!(first.peer_is_current());
        assert!(!second.live_peer_is_current());
        drop(peer_a);
        Ok(())
    }

    /// ペインの照会はパスを受け取らず、場所の照会は正しい値とUTF-8だけを使う。
    #[test]
    fn catalog_limits_paths_to_matched_location_replies() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let mut reply = [0; CATALOG_BYTES];
        reply[..CHALLENGE_BYTES].copy_from_slice(nonce.as_bytes());
        let session = "5ad37c860b394ca18cf3a6c6437b671b";
        reply[CATALOG_SESSION_OFFSET..].copy_from_slice(session.as_bytes());
        reply[32] = b'f';
        assert_eq!(
            catalog_location(nonce, CatalogRequest::Pair, &reply),
            TerminalSessionKey::parse(session).map(|session_key| CatalogReply {
                location: CatalogLocation::Paired,
                session_key
            })
        );
        assert_eq!(
            catalog_location(nonce, CatalogRequest::Location, &reply),
            None
        );

        let path = r"C:\架空のフォルダー";
        reply[32] = b'p';
        reply[33..35].copy_from_slice(&(path.len() as u16).to_le_bytes());
        reply[35..35 + path.len()].copy_from_slice(path.as_bytes());
        assert_eq!(
            catalog_location(nonce, CatalogRequest::Location, &reply),
            TerminalSessionKey::parse(session).map(|session_key| CatalogReply {
                location: CatalogLocation::Directory(PathBuf::from(path)),
                session_key
            })
        );
        assert_eq!(catalog_location(nonce, CatalogRequest::Pair, &reply), None);
        assert_eq!(
            catalog_location("another", CatalogRequest::Location, &reply),
            None
        );
        reply[CATALOG_SESSION_OFFSET - 1] = 1;
        assert_eq!(
            catalog_location(nonce, CatalogRequest::Location, &reply),
            None
        );
        reply[CATALOG_SESSION_OFFSET - 1] = 0;
        reply[CATALOG_SESSION_OFFSET] = b'Z';
        assert_eq!(
            catalog_location(nonce, CatalogRequest::Location, &reply),
            None
        );
    }

    /// 新しい応答を受け取った後、同じ応答を再送した接続を破棄する。
    #[test]
    fn rejects_a_response_from_an_earlier_request() -> Result<(), Box<dyn std::error::Error>> {
        let mut pipe = TerminalPipe::new()?;
        let client_path = format!(r"\\.\pipe\{}", pipe.name());
        let (release, hold) = mpsc::channel::<()>();
        let worker = thread::spawn(move || -> std::io::Result<()> {
            let mut client = OpenOptions::new()
                .read(true)
                .write(true)
                .open(client_path)?;
            let mut previous = [b'a'; RESPONSE_BYTES];
            client.read_exact(&mut previous[..CHALLENGE_BYTES])?;
            client.write_all(&previous)?;

            let mut current = [0; CHALLENGE_BYTES];
            client.read_exact(&mut current)?;
            client.write_all(&previous)?;
            let _ = hold.recv_timeout(Duration::from_secs(2));
            Ok(())
        });
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            pipe.connect(&std::env::current_exe()?)?;
            let (_, location) = pipe.request()?;
            assert_eq!(location, LocationCode::A);
            assert!(pipe.peer_is_current());
            assert!(pipe.request().is_err());
            assert!(!pipe.peer_is_current());
            assert!(pipe.request().is_err());
            Ok(())
        })();
        pipe.disconnect();
        drop(release);
        let worker_result = worker
            .join()
            .map_err(|_| "試験用のパイプ応答が失敗しました。");
        result?;
        worker_result??;
        Ok(())
    }

    /// 期限切れの応答を分割して受け取っても、新しい照会の応答だけを返す。
    #[test]
    fn recovers_after_discarding_a_late_response() -> Result<(), Box<dyn std::error::Error>> {
        let mut pipe = TerminalPipe::new()?;
        let client_path = format!(r"\\.\pipe\{}", pipe.name());
        let (send, send_next) = mpsc::channel::<()>();
        let (written, wait_written) = mpsc::channel::<()>();
        let timeout = Duration::from_secs(4);
        let worker = thread::spawn(move || -> Result<(), &'static str> {
            let error = "試験用パイプの入出力が失敗しました。";
            let mut client = OpenOptions::new()
                .read(true)
                .write(true)
                .open(client_path)
                .map_err(|_| error)?;
            let mut previous = [b'a'; RESPONSE_BYTES];
            client
                .read_exact(&mut previous[..CHALLENGE_BYTES])
                .map_err(|_| error)?;
            for part in [&previous[..8], &previous[8..]] {
                send_next.recv_timeout(timeout).map_err(|_| error)?;
                client.write_all(part).map_err(|_| error)?;
                written.send(()).map_err(|_| error)?;
            }

            let mut current = [b'b'; RESPONSE_BYTES];
            client
                .read_exact(&mut current[..CHALLENGE_BYTES])
                .map_err(|_| error)?;
            assert_ne!(current[..CHALLENGE_BYTES], previous[..CHALLENGE_BYTES]);
            client.write_all(&current).map_err(|_| error)?;
            let _ = send_next.recv_timeout(timeout);
            Ok(())
        });
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            pipe.connect(&std::env::current_exe()?)?;
            assert_eq!(pipe.live_request()?, None);
            assert!(pipe.live_peer_is_current());

            send.send(())?;
            wait_written.recv_timeout(timeout)?;
            assert!(!pipe.peer_is_current());
            assert!(pipe.live_peer_is_current());
            assert_eq!(pipe.live_request()?, None);

            send.send(())?;
            wait_written.recv_timeout(timeout)?;
            let (_, code) = pipe
                .live_request()?
                .ok_or("新しい応答を確認できませんでした。")?;
            assert_eq!(code, LocationCode::B);
            assert!(pipe.peer_is_current());
            Ok(())
        })();
        pipe.disconnect();
        drop(send);
        let worker_result = worker
            .join()
            .map_err(|_| "試験用のパイプ応答が失敗しました。");
        result?;
        worker_result??;
        Ok(())
    }
}
