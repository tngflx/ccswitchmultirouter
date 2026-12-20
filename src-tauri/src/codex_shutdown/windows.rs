use std::collections::HashMap;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::slice;

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, RtlNtStatusToDosError, SetLastError, ERROR_ACCESS_DENIED,
    ERROR_GEN_FAILURE, ERROR_INTERNAL_ERROR, ERROR_INVALID_DATA, ERROR_NOT_FOUND,
    ERROR_NO_MORE_FILES, ERROR_SHUTDOWN_IN_PROGRESS, ERROR_SHUTDOWN_IS_SCHEDULED, ERROR_SUCCESS,
    FILETIME, INVALID_HANDLE_VALUE, LUID, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL,
    STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, ImpersonateSelf, LookupPrivilegeValueW, RevertToSelf,
    SecurityImpersonation, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Shutdown::{
    InitiateShutdownW, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_APPLICATION,
    SHTDN_REASON_MINOR_OTHER, SHUTDOWN_POWEROFF,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetProcessTimes, OpenProcess, OpenThreadToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};

use crate::process_identity::{
    process_identity_result, process_liveness_result, ProcessIdentity, ProcessIdentityError,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RequestError {
    AlreadyScheduled,
    Windows(u32),
}

pub(super) fn windows_session_is_shutting_down() -> bool {
    (unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) }) != 0
}

pub(super) fn request_shutdown() -> Result<(), RequestError> {
    // Scope the privilege to a fresh thread. Its impersonation token is
    // discarded when the thread exits even if reverting the token fails.
    std::thread::Builder::new()
        .spawn(request_shutdown_on_thread)
        .map_err(|error| {
            RequestError::Windows(
                error
                    .raw_os_error()
                    .map_or(ERROR_GEN_FAILURE, |code| code as u32),
            )
        })?
        .join()
        .map_err(|_| RequestError::Windows(ERROR_INTERNAL_ERROR))?
}

fn request_shutdown_on_thread() -> Result<(), RequestError> {
    let mut luid = LUID::default();
    if unsafe { LookupPrivilegeValueW(null(), SE_SHUTDOWN_NAME, &mut luid) } == 0 {
        return Err(RequestError::Windows(last_error()));
    }

    let _impersonation = ThreadImpersonation::begin().map_err(RequestError::Windows)?;
    let mut token = null_mut();
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_ADJUST_PRIVILEGES, 1, &mut token) } == 0 {
        return Err(RequestError::Windows(last_error()));
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let privilege = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    unsafe { SetLastError(ERROR_SUCCESS) };
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privilege,
            0,
            null_mut(),
            null_mut(),
        )
    };
    let error = unsafe { GetLastError() };
    if adjusted == 0 || error != ERROR_SUCCESS {
        // Windows can return success from AdjustTokenPrivileges even when the
        // account does not hold SeShutdownPrivilege.
        return Err(RequestError::Windows(if error == ERROR_SUCCESS {
            ERROR_GEN_FAILURE
        } else {
            error
        }));
    }

    let result = unsafe {
        InitiateShutdownW(
            null(),
            null(),
            0,
            SHUTDOWN_POWEROFF,
            SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_MINOR_OTHER | SHTDN_REASON_FLAG_PLANNED,
        )
    };
    shutdown_result(result)
}

fn shutdown_result(code: u32) -> Result<(), RequestError> {
    match code {
        ERROR_SUCCESS => Ok(()),
        ERROR_SHUTDOWN_IN_PROGRESS | ERROR_SHUTDOWN_IS_SCHEDULED => {
            Err(RequestError::AlreadyScheduled)
        }
        error => Err(RequestError::Windows(error)),
    }
}

struct ThreadImpersonation;

impl ThreadImpersonation {
    fn begin() -> Result<Self, u32> {
        if unsafe { ImpersonateSelf(SecurityImpersonation) } == 0 {
            return Err(last_error());
        }
        Ok(Self)
    }
}

impl Drop for ThreadImpersonation {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == 0 {
            log::error!(
                "Failed to revert the Windows shutdown request thread token (Win32 {})",
                last_error()
            );
        }
    }
}

struct SnapshotProcess {
    pid: u32,
    parent_pid: u32,
    name: String,
}

#[derive(Debug)]
struct ObservedProcess {
    parent_pid: u32,
    identity: ProcessIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessRole {
    ElectronChild,
    AppServer,
    Other,
}

pub(super) fn check_codex_processes(verified_desktops: &[ProcessIdentity]) -> Result<bool, u32> {
    let mut observed = Vec::new();
    for process in codex_process_snapshot()? {
        let identity = process_identity_result(process.pid).map_err(identity_error_code)?;
        let name = Path::new(&identity.executable_path)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ERROR_INVALID_DATA)?;
        if !name.eq_ignore_ascii_case(&process.name) {
            return Err(ERROR_INVALID_DATA);
        }
        if name.eq_ignore_ascii_case("ChatGPT.exe") && !is_packaged_codex(&identity.executable_path)
        {
            continue;
        }
        observed.push(ObservedProcess {
            parent_pid: process.parent_pid,
            identity,
        });
    }
    let external = has_external_codex_process(observed, verified_desktops, read_codex_role)?;
    for desktop in verified_desktops {
        let alive = process_liveness_result(desktop.pid).map_err(identity_error_code)?;
        let identity = process_identity_result(desktop.pid).map_err(identity_error_code)?;
        if !alive || !desktop.matches(&identity) {
            return Err(ERROR_NOT_FOUND);
        }
    }
    Ok(external)
}

fn has_external_codex_process(
    mut observed: Vec<ObservedProcess>,
    verified_desktops: &[ProcessIdentity],
    mut read_role: impl FnMut(&ProcessIdentity) -> Result<ProcessRole, u32>,
) -> Result<bool, u32> {
    let roots: HashMap<_, _> = verified_desktops
        .iter()
        .map(|identity| (identity.pid, identity))
        .collect();
    if !verified_desktops.iter().all(|desktop| {
        observed
            .iter()
            .any(|process| process.identity.matches(desktop))
    }) {
        return Err(ERROR_NOT_FOUND);
    }

    // A recycled parent PID can point to a different, younger process.
    // Only edges to older, already verified shells can grant membership.
    observed.sort_unstable_by_key(|process| process.identity.started_at_ticks);
    let mut shells: HashMap<u32, (&ProcessIdentity, &ProcessIdentity)> = HashMap::new();
    for process in &observed {
        let identity = &process.identity;
        if let Some(root) = roots.get(&identity.pid) {
            shells.insert(identity.pid, (identity, root));
            continue;
        }
        let Some(&(parent, root)) = shells.get(&process.parent_pid) else {
            return Ok(true);
        };
        if parent.started_at_ticks >= identity.started_at_ticks {
            return Ok(true);
        }
        if root.same_executable(identity) {
            if read_role(identity)? != ProcessRole::ElectronChild {
                return Ok(true);
            }
            shells.insert(identity.pid, (identity, root));
        } else if parent.pid != root.pid
            || !is_bundled_app_server(root, identity)
            || read_role(identity)? != ProcessRole::AppServer
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_codex_role(identity: &ProcessIdentity) -> Result<ProcessRole, u32> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, identity.pid) };
    if process.is_null() {
        return Err(last_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(last_error());
    }
    let creation_ticks =
        (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    if creation_ticks != identity.started_at_ticks
        || exit.dwHighDateTime != 0
        || exit.dwLowDateTime != 0
    {
        return Err(ERROR_NOT_FOUND);
    }

    // Query the command line only after the image and parent chain match.
    // Without its role, the same installed image can still be a separate
    // Desktop main process or an interactive CLI.
    let mut bytes = 0;
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessCommandLineInformation,
            null_mut(),
            0,
            &mut bytes,
        )
    };
    if !matches!(
        status,
        STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW
    ) {
        return Err(nt_error(status));
    }
    // The command line length in UNICODE_STRING is a two-byte byte count.
    let header_size = size_of::<UNICODE_STRING>();
    if !(header_size..=header_size + usize::from(u16::MAX) + 2).contains(&(bytes as usize)) {
        return Err(ERROR_INVALID_DATA);
    }
    let mut response = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    let base = response.as_mut_ptr();
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessCommandLineInformation,
            base.cast(),
            bytes,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(nt_error(status));
    }
    // The buffer is aligned for UNICODE_STRING. Validate that the returned
    // string stays within the allocation before reading it.
    let command_line = unsafe { base.cast::<UNICODE_STRING>().read() };
    let byte_len = usize::from(command_line.Length);
    let offset = (command_line.Buffer as usize)
        .checked_sub(base as usize)
        .ok_or(ERROR_INVALID_DATA)?;
    if byte_len == 0
        || !byte_len.is_multiple_of(size_of::<u16>())
        || !offset.is_multiple_of(size_of::<u16>())
        || offset < header_size
        || offset
            .checked_add(byte_len)
            .is_none_or(|end| end > bytes as usize)
    {
        return Err(ERROR_INVALID_DATA);
    }
    let input = unsafe {
        slice::from_raw_parts(
            base.cast::<u8>().add(offset).cast::<u16>(),
            byte_len / size_of::<u16>(),
        )
    };
    parse_command_line_role(input)
}

fn nt_error(status: i32) -> u32 {
    match unsafe { RtlNtStatusToDosError(status) } {
        ERROR_SUCCESS => ERROR_INVALID_DATA,
        code => code,
    }
}

fn parse_command_line_role(command_line: &[u16]) -> Result<ProcessRole, u32> {
    if command_line.is_empty() || command_line.contains(&0) {
        return Err(ERROR_INVALID_DATA);
    }
    let mut terminated = command_line.to_vec();
    terminated.push(0);
    let mut count = 0;
    let argv = unsafe { CommandLineToArgvW(terminated.as_ptr(), &mut count) };
    if argv.is_null() {
        return Err(last_error());
    }
    if count <= 0 || count as usize > command_line.len() {
        unsafe { LocalFree(argv.cast()) };
        return Err(ERROR_INVALID_DATA);
    }
    let args = unsafe { slice::from_raw_parts(argv, count as usize) };
    let mut args = args
        .iter()
        .skip(1)
        .map(|&arg| {
            let len = (0..).take_while(|&i| unsafe { *arg.add(i) } != 0).count();
            String::from_utf16_lossy(unsafe { slice::from_raw_parts(arg, len) })
        })
        .peekable();
    let role = if args
        .peek()
        .is_some_and(|arg| arg.eq_ignore_ascii_case("app-server"))
    {
        ProcessRole::AppServer
    } else if args.any(|arg| is_electron_process_type(&arg)) {
        ProcessRole::ElectronChild
    } else {
        ProcessRole::Other
    };
    unsafe { LocalFree(argv.cast()) };
    Ok(role)
}

fn is_electron_process_type(argument: &str) -> bool {
    matches!(
        argument,
        "--type=renderer" | "--type=gpu-process" | "--type=utility" | "--type=crashpad-handler"
    )
}

fn is_bundled_app_server(desktop: &ProcessIdentity, child: &ProcessIdentity) -> bool {
    Path::new(&desktop.executable_path)
        .parent()
        .is_some_and(|directory| {
            let expected = directory.join("resources").join("codex.exe");
            expected
                .to_str()
                .is_some_and(|expected| expected.eq_ignore_ascii_case(&child.executable_path))
        })
}

fn is_packaged_codex(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let parts = path.split(['\\', '/']);
    parts.clone().zip(parts.skip(1)).any(|(parent, package)| {
        parent == "windowsapps"
            && (package.starts_with("openai.codex_")
                || package.starts_with("openai.codex.preview_"))
    })
}

fn codex_process_snapshot() -> Result<Vec<SnapshotProcess>, u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { SetLastError(ERROR_SUCCESS) };
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(last_error());
    }

    let mut processes = Vec::new();
    loop {
        let name_end = entry
            .szExeFile
            .iter()
            .position(|unit| *unit == 0)
            .ok_or(ERROR_INVALID_DATA)?;
        let name = String::from_utf16_lossy(&entry.szExeFile[..name_end]);
        if is_candidate_process(&name) {
            processes.push(SnapshotProcess {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name,
            });
        }
        unsafe { SetLastError(ERROR_SUCCESS) };
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            let error = last_error();
            return if error == ERROR_NO_MORE_FILES {
                Ok(processes)
            } else {
                Err(error)
            };
        }
    }
}

fn is_candidate_process(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "codex.exe" | "chatgpt.exe")
        || (name.starts_with("codex-") && name.ends_with(".exe"))
}

fn identity_error_code(error: ProcessIdentityError) -> u32 {
    match error {
        ProcessIdentityError::AccessDenied => ERROR_ACCESS_DENIED,
        ProcessIdentityError::NotFound => ERROR_NOT_FOUND,
        ProcessIdentityError::Unavailable(0) => ERROR_INVALID_DATA,
        ProcessIdentityError::Unavailable(code) => code,
    }
}

fn last_error() -> u32 {
    match unsafe { GetLastError() } {
        ERROR_SUCCESS => ERROR_GEN_FAILURE,
        code => code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: &str =
        r"C:\Program Files\WindowsApps\OpenAI.Codex_1_x64__fixture\app\ChatGPT.exe";
    const BUNDLED_CODEX: &str =
        r"C:\Program Files\WindowsApps\OpenAI.Codex_1_x64__fixture\app\resources\codex.exe";
    const CLI: &str = r"C:\Tools\codex.exe";

    fn process(pid: u32, parent_pid: u32, started_at_ticks: u64, path: &str) -> ObservedProcess {
        ObservedProcess {
            parent_pid,
            identity: ProcessIdentity {
                pid,
                executable_path: path.to_owned(),
                started_at_ticks,
            },
        }
    }

    fn unknown_role(_: &ProcessIdentity) -> Result<ProcessRole, u32> {
        Ok(ProcessRole::Other)
    }

    #[test]
    fn permits_shell_descendants_and_direct_bundled_app_server() {
        let root = process(10, 2, 100, DESKTOP);
        let identity = root.identity.clone();
        let observed = vec![
            process(13, 12, 124, DESKTOP),
            process(11, 10, 110, BUNDLED_CODEX),
            process(12, 10, 120, DESKTOP),
            root,
        ];
        assert_eq!(
            has_external_codex_process(observed, &[identity], |process| {
                Ok(if process.pid == 11 {
                    ProcessRole::AppServer
                } else {
                    ProcessRole::ElectronChild
                })
            }),
            Ok(false)
        );
    }

    #[test]
    fn blocks_other_instances_and_codex_under_an_unverified_parent() {
        let external = [
            process(20, 2, 110, DESKTOP),
            process(20, 2, 110, BUNDLED_CODEX),
            process(20, 10, 110, CLI),
            process(20, 50, 110, BUNDLED_CODEX),
            process(20, 10, 90, DESKTOP),
            process(20, 10, 110, DESKTOP),
            process(20, 10, 110, BUNDLED_CODEX),
        ];
        for child in external {
            let root = process(10, 2, 100, DESKTOP);
            let identity = root.identity.clone();
            assert_eq!(
                has_external_codex_process(vec![root, child], &[identity], unknown_role),
                Ok(true)
            );
        }
    }

    #[test]
    fn rejects_missing_and_reused_desktop_process_ids() {
        let identity = process(10, 2, 100, DESKTOP).identity;
        assert_eq!(
            has_external_codex_process(vec![], std::slice::from_ref(&identity), unknown_role),
            Err(ERROR_NOT_FOUND)
        );
        let reused = process(10, 2, 120, DESKTOP);
        assert_eq!(
            has_external_codex_process(vec![reused], &[identity], unknown_role),
            Err(ERROR_NOT_FOUND)
        );
    }

    #[test]
    fn process_role_uses_exact_arguments() {
        let parse =
            |input: &str| parse_command_line_role(&input.encode_utf16().collect::<Vec<_>>());
        assert_eq!(
            parse(r#""C:\Program Files\ChatGPT.exe" --type=renderer --lang=en"#),
            Ok(ProcessRole::ElectronChild)
        );
        assert_eq!(
            parse(r#""C:\Program Files\codex.exe" "app-server" --listen stdio://"#),
            Ok(ProcessRole::AppServer)
        );
        assert_eq!(
            parse(r#""C:\Program Files\codex.exe" exec "app-server""#),
            Ok(ProcessRole::Other)
        );
        assert_eq!(
            parse(r#""C:\Program Files\ChatGPT.exe" "--url=--type=renderer""#),
            Ok(ProcessRole::Other)
        );
        assert_eq!(parse("codex.exe\0"), Err(ERROR_INVALID_DATA));
    }

    #[test]
    fn failed_role_probe_blocks_classification() {
        let root = process(10, 2, 100, DESKTOP);
        let identity = root.identity.clone();
        let child = process(20, 10, 110, BUNDLED_CODEX);
        assert_eq!(
            has_external_codex_process(vec![root, child], &[identity], |_| {
                Err(ERROR_ACCESS_DENIED)
            }),
            Err(ERROR_ACCESS_DENIED)
        );
    }

    #[test]
    fn recognizes_candidates_and_checks_unified_shell_package_path() {
        assert!(is_candidate_process("CoDeX.exe"));
        assert!(is_candidate_process("codex-x86_64-pc-windows-msvc.exe"));
        assert!(is_candidate_process("ChatGPT.exe"));
        assert!(!is_candidate_process("not-codex.exe"));
        assert!(is_packaged_codex(DESKTOP));
        assert!(is_packaged_codex(
            r"C:\Program Files\WindowsApps\OpenAI.Codex.Preview_1_x64__fixture\app\ChatGPT.exe"
        ));
        assert!(!is_packaged_codex(
            r"C:\Program Files\WindowsApps\OpenAI.ChatGPT_1_x64__fixture\app\ChatGPT.exe"
        ));
        assert!(!is_packaged_codex(
            r"C:\Tools\OpenAI.Codex_1_x64__fixture\app\ChatGPT.exe"
        ));
    }

    #[test]
    fn distinguishes_windows_shutdown_conflicts() {
        assert_eq!(shutdown_result(ERROR_SUCCESS), Ok(()));
        for code in [ERROR_SHUTDOWN_IS_SCHEDULED, ERROR_SHUTDOWN_IN_PROGRESS] {
            assert_eq!(shutdown_result(code), Err(RequestError::AlreadyScheduled));
        }
        assert_eq!(
            shutdown_result(ERROR_ACCESS_DENIED),
            Err(RequestError::Windows(ERROR_ACCESS_DENIED))
        );
    }
}
