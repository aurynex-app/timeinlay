#pragma once

#include <CoreGraphics/CoreGraphics.h>
#include <libproc.h>
#include <sys/proc_info.h>

// ログインセッション全体の最後の入力からの経過秒数だけを取得する。
static inline double timeinlayInputAgeSeconds(void) {
    return CGEventSourceSecondsSinceLastEventType(
        kCGEventSourceStateCombinedSessionState,
        kCGAnyInputEventType
    );
}

// 入力イベントの累積件数だけを取得し、入力時刻の再計算が必要かを照合する。
static inline uint32_t timeinlayInputEventCount(void) {
    return CGEventSourceCounterForEventType(
        kCGEventSourceStateCombinedSessionState,
        kCGAnyInputEventType
    );
}

// 起動元を照合するため、対象の親プロセスIDだけを取得する。
static inline pid_t timeinlayParentPID(pid_t pid) {
    struct proc_bsdinfo info;
    int size = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info));
    return size == (int)sizeof(info) ? (pid_t)info.pbi_ppid : -1;
}
