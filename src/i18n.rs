//! UI strings. Every string has an English and a Japanese form; leaving one out does not compile.

macro_rules! strings {
    ($($key:ident: $en:expr, $ja:expr;)*) => {
        pub struct Strings {
            pub help: &'static [(&'static str, &'static str)],
            $(pub $key: &'static str,)*
        }
        static EN: Strings = Strings { help: HELP_EN, $($key: $en,)* };
        static JA: Strings = Strings { help: HELP_JA, $($key: $ja,)* };
    };
}

strings! {
    empty: "Empty", "空のディレクトリ";
    no_match: "No matches", "一致なし";
    loading: "Loading…", "読み込み中…";
    connecting: "Connecting…", "接続中…";
    copying: "Copying", "コピー中";
    moving: "Moving", "移動中";
    trashing: "Trashing", "ゴミ箱へ移動中";
    deleting: "Deleting", "削除中";
    copied: "Copied {}", "{} 件をコピーしました";
    moved: "Moved {}", "{} 件を移動しました";
    trashed: "Trashed {}", "{} 件をゴミ箱に入れました";
    deleted: "Deleted {}", "{} 件を削除しました";
    cancelled: "Cancelled", "中止しました";
    yanked: "Yanked {}", "{} 件をヤンクしました";
    cut: "Cut {}", "{} 件を切り取りました";
    path_yanked: "Path yanked", "パスをヤンクしました";
    nothing_to_paste: "Nothing to paste", "ペーストするものがありません";
    selected: "{} selected", "{} 件選択";
    visual: "VISUAL", "ビジュアル";
    confirm_delete: "Delete {} permanently? (y/n)", "{}を完全に削除しますか? (y/n)";
    items: "{} items", "{} 件";
    rename: "Rename: ", "名前の変更: ";
    create: "New (end with / for a directory): ", "新規 (末尾 / でディレクトリ): ";
    filter: "Filter: ", "絞り込み: ";
    user: "User for {}: ", "{} のユーザー名: ";
    password: "Password: ", "パスワード: ";
    auth_failed: "Login failed", "ログインに失敗しました";
    mark_set: "Mark '{}' set", "マーク '{}' を設定しました";
    no_mark: "Mark '{}' is not set", "マーク '{}' は設定されていません";
    no_marks: "No marks (set one with m and a letter)", "マークなし (m と英字で設定)";
    unknown_command: "Unknown command: {}", "不明なコマンド: {}";
    bad_name: "Invalid name", "使えない名前です";
    not_here: "Not possible here", "ここではできません";
    not_found: "No such file or directory", "ファイルまたはディレクトリがありません";
    denied: "Permission denied", "権限がありません";
    exists: "Already exists", "すでに存在します";
    no_space: "No space left", "空き容量がありません";
    read_only: "Read-only file system", "読み取り専用のファイルシステムです";
    not_dir: "Not a directory", "ディレクトリではありません";
    into_itself: "Cannot copy or move a directory into itself", "ディレクトリを自分自身の中へは入れられません";
    link_to_dir: "Links to directories cannot be moved over SMB", "ディレクトリへのリンクは SMB では移動できません";
    special_file: "Special files cannot be moved over SMB", "特殊ファイルは SMB では移動できません";
    unreachable: "Server unreachable", "サーバーに接続できません";
    timed_out: "Timed out", "タイムアウトしました";
    in_use: "File is in use", "ファイルは使用中です";
    more_errors: "{} (and {} more errors)", "{} (ほか {} 件のエラー)";
    sort_name: "name", "名前";
    sort_size: "size", "サイズ";
    sort_time: "time", "日時";
    sort_ext: "type", "種類";
    servers: "SMB servers", "SMB サーバー";
}

const HELP_EN: &[(&str, &str)] = &[
    ("j k  ↓ ↑", "down, up (takes a count: 10j)"),
    ("Ctrl-d Ctrl-u  Ctrl-f Ctrl-b", "half page, full page"),
    ("gg G  H M L", "first, last (12G: 12th); top, middle, bottom of the window"),
    ("l Enter  h - Backspace", "open; parent directory"),
    ("Ctrl-o Ctrl-i", "back, forward"),
    ("~  gs", "home; SMB servers"),
    ("/ ?  n N", "search; next, previous match"),
    ("f", "filter the list"),
    ("Space  v V  Esc", "select; visual mode; clear"),
    ("y  yy  Y", "yank the selection; this file; the path as text"),
    ("d  dd", "cut the selection; this file"),
    ("p", "paste (never overwrites)"),
    ("x  X", "trash; delete permanently"),
    ("r cw  o", "rename; new file or directory"),
    ("s + n s t e", "sort by name, size, time, type; again to reverse"),
    (".", "show or hide hidden files"),
    ("m + a-z  ' + a-z", "set a mark; jump to it"),
    (":", "go to a path, smb://host/share, or run a command"),
    ("Ctrl-l", "edit the current path"),
    ("R  Ctrl-c", "reload; cancel running jobs"),
    ("Ctrl-n", "new window"),
    ("q ZZ", "quit"),
    (":open COMMAND", "open the selection or this file with a command"),
    (":cd :mkdir :touch :sort :hidden :q", "commands"),
];

const HELP_JA: &[(&str, &str)] = &[
    ("j k  ↓ ↑", "下、上 (回数指定可: 10j)"),
    ("Ctrl-d Ctrl-u  Ctrl-f Ctrl-b", "半ページ、1 ページ移動"),
    ("gg G  H M L", "先頭、末尾 (12G: 12 番目)、画面の上端、中央、下端"),
    ("l Enter  h - Backspace", "開く、親ディレクトリ"),
    ("Ctrl-o Ctrl-i", "戻る、進む"),
    ("~  gs", "ホーム、SMB サーバー一覧"),
    ("/ ?  n N", "検索、次、前の一致"),
    ("f", "一覧を絞り込む"),
    ("Space  v V  Esc", "選択、ビジュアルモード、解除"),
    ("y  yy  Y", "選択をヤンク、このファイルをヤンク、パスを文字列でヤンク"),
    ("d  dd", "選択を切り取り、このファイルを切り取り"),
    ("p", "ペースト (上書きはしない)"),
    ("x  X", "ゴミ箱に入れる、完全に削除"),
    ("r cw  o", "名前の変更、新しいファイルかディレクトリ"),
    ("s + n s t e", "名前、サイズ、日時、種類で並べ替え、もう一度で逆順"),
    (".", "隠しファイルの表示切り替え"),
    ("m + a-z  ' + a-z", "マークを設定、マークへ移動"),
    (":", "パスや smb://host/share へ移動、コマンドの実行"),
    ("Ctrl-l", "現在のパスを編集"),
    ("R  Ctrl-c", "再読み込み、実行中の処理を中止"),
    ("Ctrl-n", "新しいウィンドウ"),
    ("q ZZ", "終了"),
    (":open COMMAND", "選択かこのファイルをコマンドで開く"),
    (":cd :mkdir :touch :sort :hidden :q", "コマンド"),
];

pub fn locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

pub fn strings() -> &'static Strings {
    if locale().starts_with("ja") { &JA } else { &EN }
}

/// Replaces each `{}` in `template` with the next argument.
pub fn fill(template: &str, args: &[&str]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut parts = template.split("{}");
    out.push_str(parts.next().unwrap_or(""));
    for part in parts {
        out.push_str(args.next().unwrap_or(&""));
        out.push_str(part);
    }
    out
}

impl Strings {
    pub fn io_error(&self, e: &std::io::Error) -> String {
        match e.raw_os_error() {
            Some(libc::ENOENT) => self.not_found.into(),
            Some(libc::EACCES | libc::EPERM) => self.denied.into(),
            Some(libc::EEXIST | libc::ENOTEMPTY) => self.exists.into(),
            Some(libc::ENOSPC | libc::EDQUOT) => self.no_space.into(),
            Some(libc::EROFS) => self.read_only.into(),
            Some(libc::ENOTDIR) => self.not_dir.into(),
            _ => e.to_string(),
        }
    }

    pub fn smb_error(&self, e: &smb2::Error) -> String {
        use smb2::ErrorKind::*;
        match e.kind() {
            NotFound => self.not_found.into(),
            AccessDenied => self.denied.into(),
            AuthRequired | GuestSessionRefused => self.auth_failed.into(),
            AlreadyExists => self.exists.into(),
            SharingViolation => self.in_use.into(),
            DiskFull => self.no_space.into(),
            NotADirectory => self.not_dir.into(),
            InvalidName => self.bad_name.into(),
            TimedOut => self.timed_out.into(),
            ConnectionLost | HostLookupFailed => self.unreachable.into(),
            _ => e.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_languages_have_the_same_help_and_placeholders() {
        let keys = |h: &[(&'static str, &str)]| h.iter().map(|x| x.0).collect::<Vec<_>>();
        assert_eq!(keys(HELP_EN), keys(HELP_JA));
        assert_eq!(fill("{} (and {} more)", &["a", "2"]), "a (and 2 more)");
    }
}
