// 前面PTYの所属・プロセスグループと、同じユーザーの作業ディレクトリを確認する。

#include "../macos-observation/InputAge.h"
#include <libproc.h>
#include <stdint.h>
#include <string.h>
#include <sys/proc_info.h>
#include <sys/stat.h>
#include <unistd.h>

// 同じ端末・前面プロセスであることを比較するため、PIDの起動時刻も保持する。
struct TimeInlayTerminalProcess {
    uint32_t group;
    uint32_t pid;
    uint64_t start_seconds;
    uint64_t start_microseconds;
    uint32_t session_pid;
    uint64_t session_start_seconds;
    uint64_t session_start_microseconds;
};

// BSD情報を取り直し、前面・同じユーザー・同じ起動インスタンスを確かめる。
static inline int timeinlayTerminalIdentity(pid_t pid, uint32_t device, struct proc_bsdinfo *info) {
    int size = (int)sizeof(*info);
    return proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info, size) == size
        && info->pbi_uid == getuid() && info->pbi_ruid == getuid()
        && info->e_tdev == device && info->e_tpgid != 0 && info->pbi_pgid == info->e_tpgid;
}

// 端末を使い続けているセッションの起点を、前面ジョブとは別に確認する。
static inline void timeinlayTerminalSession(pid_t foreground, uint32_t device,
                                           struct TimeInlayTerminalProcess *process) {
    pid_t session = getsid(foreground);
    struct proc_bsdinfo leader;
    int size = (int)sizeof(leader);
    if (session <= 0 || proc_pidinfo(session, PROC_PIDTBSDINFO, 0, &leader, size) != size
        || leader.pbi_uid != getuid() || leader.pbi_ruid != getuid() || leader.e_tdev != device
        || leader.pbi_pid != (uint32_t)session || getsid(session) != session
        || getsid(foreground) != session) {
        return;
    }
    process->session_pid = leader.pbi_pid;
    process->session_start_seconds = leader.pbi_start_tvsec;
    process->session_start_microseconds = leader.pbi_start_tvusec;
}

// 前面のグループを読み、作業場所を確定できたときだけ絶対パスを返す。
static inline int timeinlayTerminalDirectory(const char *tty, struct TimeInlayTerminalProcess *process,
                                             char *directory, size_t capacity) {
    struct stat terminal;
    if (lstat(tty, &terminal) != 0 || !S_ISCHR(terminal.st_mode) || terminal.st_uid != getuid()) {
        return 0;
    }
    uint32_t device = (uint32_t)terminal.st_rdev;
    pid_t pids[256];
    int used = proc_listpids(PROC_TTY_ONLY, device, pids, (int)sizeof(pids));
    if (used <= 0 || used >= (int)sizeof(pids) || used % (int)sizeof(pid_t) != 0) {
        return 0;
    }

    struct proc_bsdinfo first;
    int found = 0;
    for (int index = 0; index < used / (int)sizeof(pid_t); index++) {
        struct proc_bsdinfo info;
        if (pids[index] <= 0 || !timeinlayTerminalIdentity(pids[index], device, &info)) {
            continue;
        }
        if (found && info.e_tpgid != first.e_tpgid) {
            return 0;
        }
        // パイプラインではディレクトリを確定せず、前面グループだけを報告する。
        if (!found || info.pbi_pid < first.pbi_pid) {
            first = info;
        }
        found++;
    }
    if (!found) {
        return 0;
    }

    struct proc_bsdinfo last;
    struct proc_vnodepathinfo paths;
    int path_size = (int)sizeof(paths);
    int has_directory = found == 1 && strncmp(first.pbi_comm, "ssh", sizeof(first.pbi_comm)) != 0
        && proc_pidinfo((pid_t)first.pbi_pid, PROC_PIDVNODEPATHINFO, 0, &paths, path_size) == path_size;
    if (!timeinlayTerminalIdentity((pid_t)first.pbi_pid, device, &last)
        || last.pbi_pgid != first.pbi_pgid || last.pbi_start_tvsec != first.pbi_start_tvsec
        || last.pbi_start_tvusec != first.pbi_start_tvusec) {
        return 0;
    }
    process->group = first.pbi_pgid;
    process->pid = first.pbi_pid;
    process->start_seconds = first.pbi_start_tvsec;
    process->start_microseconds = first.pbi_start_tvusec;
    timeinlayTerminalSession((pid_t)first.pbi_pid, device, process);
    if (!has_directory) {
        return 1;
    }
    size_t length = strnlen(paths.pvi_cdir.vip_path, sizeof(paths.pvi_cdir.vip_path));
    if (paths.pvi_cdir.vip_path[0] != '/' || length >= sizeof(paths.pvi_cdir.vip_path) || length >= capacity) {
        return 1;
    }
    memcpy(directory, paths.pvi_cdir.vip_path, length + 1);
    return 2;
}
