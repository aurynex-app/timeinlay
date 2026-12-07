// 起動元から継承した端末と現在位置を調べ、試験用フォルダーとの関係だけを判定する。

import Darwin

/// シェルの現在位置が試験用フォルダーと一致するかを表し、取得できなかった場合を区別する。
enum TerminalDirectoryReading {
    case a
    case b
    case outside
    case unavailable
}

/// 既存の試験用フォルダー2件について、照合に必要な名前とファイルシステム上の同一性を保持する。
struct TerminalFixtures {
    fileprivate let a: TerminalDirectory
    fileprivate let b: TerminalDirectory

    /// それぞれが確認でき、同じディレクトリを指していない絶対パスだけを受け付ける。
    init?(a: String, b: String) {
        guard a.utf8.first == 47, b.utf8.first == 47,
            !a.utf8.contains(0), !b.utf8.contains(0),
            let first = a.withCString(TerminalDirectory.resolve),
            let second = b.withCString(TerminalDirectory.resolve),
            first.pathBytes != second.pathBytes, !first.isSameObject(as: second)
        else {
            return nil
        }
        self.a = first
        self.b = second
    }
}

/// 確認した物理パスを元のバイト表現で保持し、ディレクトリの入れ替わりも検出する。
fileprivate struct TerminalDirectory {
    let pathBytes: [UInt8]
    let device: dev_t
    let inode: ino_t

    /// リンクを解決し、現在も探索できるディレクトリの情報だけを読み取る。
    static func resolve(_ path: UnsafePointer<CChar>) -> Self? {
        guard let resolved = realpath(path, nil) else {
            return nil
        }
        defer { free(resolved) }
        var info = stat()
        guard lstat(resolved, &info) == 0, info.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
            access(resolved, X_OK) == 0
        else {
            return nil
        }
        let bytes = UnsafeBufferPointer(
            start: UnsafeRawPointer(resolved).assumingMemoryBound(to: UInt8.self),
            count: strlen(resolved)
        )
        return Self(pathBytes: Array(bytes), device: info.st_dev, inode: info.st_ino)
    }

    /// 名前の表記を使わず、ファイルシステムが返した同一性を比較する。
    func isSameObject(as other: Self) -> Bool {
        device == other.device && inode == other.inode
    }
}

/// 起動元のシェルから継承した情報だけを取得する。端末名やパスを出力しない。
enum TerminalShell {
    /// 標準入力の端末上で自分が前面プロセスグループに属するときだけ端末名を返す。
    static func currentTTY() -> String? {
        let descriptor = STDIN_FILENO
        let group = getpgrp()
        guard group > 0, isatty(descriptor) == 1, tcgetpgrp(descriptor) == group else {
            return nil
        }
        var buffer = [CChar](repeating: 0, count: Int(PATH_MAX))
        let tty = buffer.withUnsafeMutableBufferPointer { characters -> String? in
            guard let address = characters.baseAddress,
                ttyname_r(descriptor, address, characters.count) == 0
            else {
                return nil
            }
            return String(validatingUTF8: address)
        }
        guard let tty, isTTYName(tty), tcgetpgrp(descriptor) == group else {
            return nil
        }
        return tty
    }

    /// 標準TerminalのローカルPTYの名前だけを照合に使える形式とする。
    static func isTTYName(_ value: String) -> Bool {
        let prefix = "/dev/ttys"
        guard value.hasPrefix(prefix) else {
            return false
        }
        let suffix = value.utf8.dropFirst(prefix.utf8.count)
        return !suffix.isEmpty && suffix.allSatisfy { (48...57).contains($0) }
    }

    /// 実際の現在位置を読み直し、物理パスとディレクトリの同一性がそろった場合にだけ一致させる。
    static func currentDirectory(in fixtures: TerminalFixtures) -> TerminalDirectoryReading {
        guard let cwd = getcwd(nil, Int(PATH_MAX)) else {
            return .unavailable
        }
        defer { free(cwd) }
        var own = stat()
        guard let current = TerminalDirectory.resolve(cwd), lstat(".", &own) == 0,
            own.st_dev == current.device, own.st_ino == current.inode
        else {
            return .unavailable
        }

        let matchesA = current.pathBytes == fixtures.a.pathBytes
        let matchesB = current.pathBytes == fixtures.b.pathBytes
        let sameA = current.isSameObject(as: fixtures.a)
        let sameB = current.isSameObject(as: fixtures.b)
        guard matchesA == sameA, matchesB == sameB else {
            return .unavailable
        }
        if matchesA {
            return .a
        }
        if matchesB {
            return .b
        }
        return .outside
    }
}
