//! A very small translation layer.
//!
//! English is the source language: every UI string in the codebase is written
//! as `t!("Save")`, and the English literal doubles as the lookup key. When the
//! active language is Chinese the literal is mapped through [`tr`]; anything
//! missing from the table simply falls back to English, so adding a new string
//! never breaks the interface.
//!
//! Templates that carry values use explicit placeholders - `t!("{0} files", n)`
//! - because a translated template has to reorder them freely.

use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};

/// Translate a UI string: `t!("Save")` or `t!("{0} of {1}", done, total)`.
#[macro_export]
macro_rules! t {
    ($key:literal) => { $crate::i18n::tr($key) };
    ($key:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::trf($key, &[$(&$arg as &dyn ::core::fmt::Display),+])
    };
}
/// A user interface language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Lang {
    #[default]
    /// English.
    En = 0,
    /// Simplified Chinese.
    Zh = 1,
}

impl Lang {
    /// The value stored in the settings file.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Zh => "zh",
        }
    }

    /// The name shown in the language picker, always in its own language.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Zh => "简体中文",
        }
    }

    /// Parse a stored setting; unknown values mean "follow the system".
    pub fn parse(name: &str) -> Option<Lang> {
        match name.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Some(Lang::En),
            "zh" | "zh-cn" | "zh-hans" | "chinese" => Some(Lang::Zh),
            _ => None,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// Set the language used by every widget.
pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// The language currently in effect.
pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Zh,
        _ => Lang::En,
    }
}

/// True when Chinese strings should be shown.
pub fn is_zh() -> bool {
    current() == Lang::Zh
}

/// The language of the current user's desktop, used by the "auto" setting.
pub fn detect() -> Lang {
    from_env().unwrap_or_else(|| {
        #[cfg(windows)]
        {
            windows_ui_language().unwrap_or(Lang::En)
        }
        #[cfg(not(windows))]
        {
            Lang::En
        }
    })
}

/// `IMGOSSH_LANG` lets a test pin the language; otherwise the usual locale
/// variables decide.
fn from_env() -> Option<Lang> {
    for name in ["IMGOSSH_LANG", "LC_ALL", "LANGUAGE", "LANG"] {
        let Ok(value) = std::env::var(name) else {
            continue;
        };
        let lower = value.to_lowercase();
        if lower.contains("zh") {
            return Some(Lang::Zh);
        }
        if lower.starts_with("en") {
            return Some(Lang::En);
        }
    }
    None
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
}

/// The user's UI locale. The primary language id is the low ten bits and
/// `0x04` is Chinese.
#[cfg(windows)]
fn windows_ui_language() -> Option<Lang> {
    let lang = unsafe { GetUserDefaultUILanguage() };
    if lang == 0 {
        return None;
    }
    Some(match lang & 0x03ff {
        0x04 => Lang::Zh,
        _ => Lang::En,
    })
}

/// Translate one English literal.
pub fn tr(key: &'static str) -> &'static str {
    if !is_zh() {
        return key;
    }
    zh(key)
}

/// Translate a template containing `{0}`, `{1}`, ... and fill in the values.
pub fn trf(key: &'static str, args: &[&dyn Display]) -> String {
    let template = tr(key);
    let mut out = String::with_capacity(template.len() + args.len() * 8);
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        match rest[start + 1..start + end].parse::<usize>() {
            Ok(index) => {
                if let Some(value) = args.get(index) {
                    use std::fmt::Write;
                    let _ = write!(out, "{value}");
                }
            }
            // Not an index: a `{}`-style or named placeholder we leave alone.
            Err(_) => out.push_str(&rest[start..=start + end]),
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// The Chinese side of the table. Anything absent stays English.
fn zh(key: &'static str) -> &'static str {
    match key {
        "Import..." => "导入…",
        "Import SSH sessions..." => "导入 SSH 会话…",
        "Import SSH sessions" => "导入 SSH 会话",
        "Import from" => "导入来源",
        "01  Choose configuration" => "01  选择配置",
        "02  Review connections" => "02  确认连接",
        "Move your connections and groups into ImGoSSH." => "将其他 SSH 工具中的连接与分组迁移到 ImGoSSH。",
        "Choose a detected location or browse your configuration files." => "选择找到的会话位置，或手动添加配置文件。",
        "Browse..." => "手动选择…",
        "Your configurations are read locally." => "配置文件仅在本机读取。",
        "No configuration selected" => "尚未选择配置",
        "Use automatic discovery, or browse to a session file or folder." => "自动查找会话位置，或手动选择配置文件与目录。",
        "Supported files and common locations" => "支持的格式与常见路径",
        "Connection preview" => "连接预览",
        "{0} available" => "{0} 个可导入",
        "{0} duplicates" => "{0} 个重复",
        "{0} need review" => "{0} 个需检查",
        "Filter connections..." => "搜索名称、主机或分组…",
        "File notices ({0})" => "文件读取提示（{0}）",
        "{0} invalid or unsupported entries skipped." => "已跳过 {0} 个无效或不支持的条目。",
        "Duplicate connection" => "重复",
        "Review" => "检查",
        "Importable" => "可导入",
        "Connection" => "连接地址",
        "Session group" => "分组",
        "Status" => "状态",
        "No matching connections." => "没有匹配的连接。",
        "Review before connecting" => "连接前需要检查",
        "Back to locations" => "‹ 返回选择位置",
        "Existing sessions are kept." => "现有会话将保留。",
        "Sessions are locked" => "会话尚未解锁",
        "Read and preview" => "读取并预览",
        "PuTTY saved sessions" => "PuTTY 已保存的会话",
        "Registry / .reg" => "注册表 / .reg",
        "Select files..." => "选择文件…",
        "Select directory..." => "选择目录…",
        "Auto-find sessions" => "自动查找会话",
        "Search in..." => "搜索指定目录…",
        "Search for session locations" => "搜索会话文件位置",
        "Searching for session locations..." => "正在搜索会话文件位置…",
        "Found {0} session locations" => "找到 {0} 个会话文件位置",
        "Preview selected locations" => "读取所选位置并预览",
        "No session locations found. Search another directory or select files manually." => "未找到会话文件位置，请搜索其他目录或手动选择文件。",
        "Select none" => "全不选",
        "Reading configurations..." => "正在读取配置…",
        "Import worker stopped unexpectedly." => "导入任务意外中止。",
        "Found {0} connections; skipped {1} invalid or unsupported entries." => "找到 {0} 个连接，跳过 {1} 个无效或不支持的条目。",
        "No SSH connections found. Check the source format and selected path." => "未找到 SSH 连接，请检查来源格式和所选路径。",
        "Duplicate connection; skipped." => "重复连接，将跳过。",
        "Too many connections; only the first 10000 are shown." => "连接数量过多，仅显示前 10000 个。",
        "Folder: {0}" => "分组：{0}",
        "Import supported FinalShell passwords" => "导入可解码的 FinalShell 密码",
        "Password saving is disabled in settings; imported passwords will be omitted." => "设置中已关闭密码保存，导入时不保存密码。",
        "Existing sessions are kept. Duplicate host, port and user combinations are skipped. Check key paths and advanced settings before connecting." => "保留现有会话，跳过主机、端口和用户名相同的连接。连接前请检查私钥路径和高级设置。",
        "Unlock saved sessions or resolve the storage error before importing." => "请先解锁已保存的会话或解决存储错误，再导入配置。",
        "Import selected ({0})" => "导入选中项（{0}）",
        "Imported {0} connections." => "已导入 {0} 个连接。",
        "Select FinalShell conn, exported JSON files, or an exported ZIP. Common location: %LOCALAPPDATA%/finalshell/conn or ~/.finalshell/conn." => "选择 FinalShell 的 conn 目录、导出的 JSON 文件或 ZIP 压缩包。常见位置：%LOCALAPPDATA%/finalshell/conn 或 ~/.finalshell/conn。",
        "Select ~/.ssh/config. Include, Match, proxies and commands require manual configuration." => "选择 ~/.ssh/config。Include、Match、代理及命令需要手动配置。",
        "Select .xsh files or the Xshell Sessions directory." => "选择 .xsh 文件或 Xshell 的 Sessions 目录。",
        "Select a .reg export of HKEY_CURRENT_USER/Software/SimonTatham/PuTTY/Sessions." => "选择从 HKEY_CURRENT_USER/Software/SimonTatham/PuTTY/Sessions 导出的 .reg 文件。",
        "Select MobaXterm.ini or an exported .mxtsessions file." => "选择 MobaXterm.ini 或导出的 .mxtsessions 文件。",
        "Select profiles/default.v10/terminal/user.sessions." => "选择 profiles/default.v10/terminal/user.sessions 文件。",
        "Select SecureCRT .ini files or the Sessions directory." => "选择 SecureCRT 的 .ini 文件或 Sessions 目录。",
        "Skipped a connection with an invalid host or port." => "已跳过主机或端口无效的连接。",
        "Could not parse configuration file: {0}" => "无法解析配置文件：{0}",
        "Import directory nesting is too deep." => "导入目录嵌套层级过深。",
        "Cannot read import path" => "无法读取导入路径",
        "Too many files in the import." => "导入文件数量过多。",
        "Invalid FinalShell ZIP archive" => "FinalShell ZIP 压缩包无效",
        "Unsupported text encoding: {0}" => "不支持的文本编码：{0}",
        "Import exceeds the size limit (4 MiB per file, 64 MiB total)." => "导入数据超出大小限制（单个文件 4 MiB，总计 64 MiB）。",
        "Passwords, proxies and advanced settings must be configured manually." => "密码、代理和高级设置需要手动配置。",
        "Check private key format and configure proxies manually." => "请检查私钥格式，并手动配置代理。",
        "Passwords, private keys, proxies and advanced settings must be configured manually." => "密码、私钥、代理和高级设置需要手动配置。",
        "Encrypted auto-login credentials and proxies must be configured manually." => "加密的自动登录凭据和代理需要手动配置。",
        "OpenSSH Match blocks were skipped." => "已跳过 OpenSSH Match 配置块。",
        "OpenSSH Include files were not read; import them separately." => "未读取 OpenSSH Include 引用的文件，请单独导入。",
        "Proxies, commands, forwards and custom agents must be configured manually." => "代理、命令、端口转发和自定义认证代理需要手动配置。",
        "Unresolved OpenSSH tokens require manual editing." => "未解析的 OpenSSH 占位符需要手动编辑。",
        "Some FinalShell folder metadata is missing; check the imported group." => "缺少部分 FinalShell 文件夹信息，请检查导入后的分组。",
        "FinalShell private key references cannot be migrated; select an OpenSSH private key in session properties." => "无法迁移 FinalShell 内部私钥引用，请在会话属性中选择 OpenSSH 私钥。",
        "FinalShell password format is unsupported; enter the password when connecting." => "不支持此 FinalShell 密码格式，请在连接时输入密码。",
        "Session file encryption" => "会话文件加密",
        "Unlock your saved sessions" => "解锁后即可访问已保存的会话",
        "Protect your sessions and connection passwords" => "为会话与连接密码添加保护",
        "Enable session encryption" => "启用会话加密",
        "Without password encryption, saved server passwords are stored in plain text in sessions.toml and may be exposed to anyone who can read the file." => "不启用密码加密可能导致服务器密码泄露：已保存的服务器密码将以明文存储在 sessions.toml 中，任何能够读取此文件的人都可能获取这些密码。",
        "Enabled" => "已启用",
        "Disabled" => "已关闭",
        "Encryption is off. Sessions will be saved without a file password after applying." => "加密已关闭。应用后，会话文件将不再使用密码保护。",
        "Protect sessions.toml with a password? Existing sessions will be encrypted immediately." => "是否使用密码保护 sessions.toml？设置后将立即加密现有会话。",
        "Set password" => "设置密码",
        "Keep unencrypted" => "暂不加密",
        "Enter the password to read sessions.toml." => "请输入密码以读取 sessions.toml。",
        "Remember password in system credential store" => "保存密码到系统凭据库，下次自动解锁",
        "Without unlocking, new sessions are temporary and will not be saved." => "未解锁时，新增会话仅临时使用，不会写入会话文件。解锁后会恢复原有会话列表。",
        "Unlock" => "解锁",
        "Sessions unlocked; password preference could not be saved" => "会话已解锁，但无法保存密码偏好",
        "Incorrect password or damaged session file" => "密码错误或会话文件已损坏",
        "Continue without unlocking" => "暂不解锁",
        "Encrypt sessions.toml" => "加密 sessions.toml",
        "Current password" => "当前密码",
        "New password" => "新密码",
        "Confirm password" => "确认密码",
        "Leave the new password empty to keep the current password." => "新密码留空则保留当前密码。",
        "A forgotten password cannot be recovered. Auto-unlock is protected by your OS account." => "请妥善保管密码，遗忘后无法找回。自动解锁由当前操作系统账户保护。",
        "Password cannot be empty" => "密码不能为空",
        "Passwords do not match" => "两次输入的密码不一致",
        "Session file is encrypted" => "会话文件已加密",
        "Session file is not encrypted" => "会话文件未加密",
        "Manage encryption and password" => "管理加密与密码",
        "Could not save settings or sessions" => "无法保存设置或会话",
        "Session is temporary because sessions.toml is locked or unreadable" => "sessions.toml 尚未解锁或无法读取；此会话仅临时使用，不会保存到文件。",
        "Cannot read sessions.toml; the file will not be overwritten" => "无法读取 sessions.toml；为保护数据，不会覆盖原文件。",
        // --- generic verbs and nouns -------------------------------------
        "OK" => "确定",
        "Cancel" => "取消",
        "Connect" => "连接",
        "Open" => "打开",
        "Delete" => "删除",
        "Rename" => "重命名",
        "Duplicate" => "创建副本",
        "Browse" => "浏览",
        "Refresh" => "刷新",
        "Reject" => "拒绝",
        "Accept once" => "本次接受",
        "Accept and store" => "接受并保存",
        "Keep" => "保留",
        "Go" => "前往",
        "Name" => "名称",
        "Name:" => "名称：",
        "Size" => "大小",
        "Modified" => "修改时间",
        "Host" => "主机",
        "Port" => "端口",
        "Username" => "用户名",
        "Password" => "密码",
        "Folder" => "文件夹",
        "Protocol" => "协议",
        "Theme" => "主题",
        "Language" => "语言",
        "System default (auto)" => "跟随系统",
        "Fingerprint" => "指纹",
        "Key type" => "密钥类型",
        "Select all" => "全选",
        "Remote" => "远程",
        "Local" => "本地",

        // --- menus and toolbars ------------------------------------------
        "Session" => "会话",
        "Sessions" => "会话",
        "Terminal" => "终端",
        "Transfers" => "传输",
        "Settings" => "设置",
        "Help" => "帮助",
        "Configuration..." => "配置...",
        "New local terminal" => "新建本地终端",
        "New local terminal (Ctrl+Shift+T)" => "新建本地终端 (Ctrl+Shift+T)",
        "New SSH session" => "新建 SSH 会话",
        "New SSH session..." => "新建 SSH 会话...",
        "New SSH session here" => "在此新建 SSH 会话",
        "New SFTP session" => "新建 SFTP 会话",
        "New SFTP browser" => "新建 SFTP 浏览器",
        "New session" => "新建会话",
        "Session properties" => "会话属性",
        "Edit session" => "编辑会话",
        "Reconnect" => "重新连接",
        "Reopen" => "重新打开",
        "Reconnect\tCtrl+Shift+R" => "重新连接\tCtrl+Shift+R",
        "Close tab" => "关闭标签页",
        "Close current" => "关闭当前",
        "Close others" => "关闭其它",
        "Close to the left" => "关闭左边",
        "Close to the right" => "关闭右边",
        "Rename tab" => "重命名标签页",
        "Copy\tCtrl+Shift+C" => "复制\tCtrl+Shift+C",
        "Paste\tCtrl+Shift+V" => "粘贴\tCtrl+Shift+V",
        "Toggle SFTP browser" => "显示/隐藏 SFTP 浏览器",
        "Toggle SFTP browser\tCtrl+Shift+B" => "显示/隐藏 SFTP 浏览器\tCtrl+Shift+B",
        "Toggle sidebar\tCtrl+Shift+H" => "显示/隐藏侧边栏\tCtrl+Shift+H",
        "Show transfer queue" => "显示传输队列",
        "Clear finished" => "清除已完成",
        "About ImGoSSH" => "关于 ImGoSSH",
        "JumpServer integration" => "JumpServer 集成",
        "JumpServer connection configured. Restart JumpServer Client to use ImGoSSH. Configuration: {0}" => "已配置 JumpServer 连接。重新启动 JumpServer 客户端即可使用 ImGoSSH。配置文件：{0}",
        "Could not configure JumpServer: {0}" => "无法配置 JumpServer：{0}",
        "Open settings folder" => "打开设置目录",
        "Session log" => "会话日志",

        // --- sidebar ------------------------------------------------------
        "Search sessions" => "搜索会话",
        "+ folder" => "+ 新建文件夹",
        "New folder" => "新建文件夹",
        "New folder in {0}" => "在 {0} 中新建文件夹",
        "Rename {0}" => "重命名 {0}",
        "Delete folder" => "删除文件夹",
        "New subfolder" => "新建子文件夹",
        "Default session" => "默认会话",
        "Create a session with the + buttons at the bottom of the sessions panel." =>
            "点击会话面板底部的 + 按钮创建会话。",
        "No session - double-click a session on the left, or press Ctrl+Shift+T" =>
            "暂无会话——双击左侧会话，或按 Ctrl+Shift+T",

        // --- session editor ----------------------------------------------
        "Session name" => "会话名称",
        "Remote host" => "远程主机",
        "Remote path" => "远程路径",
        "Local path" => "本地路径",
        "SCP direction" => "SCP 方向",
        "Save password" => "保存密码",
        "Uncheck to be asked for the password on every connect" =>
            "取消勾选将在每次连接时询问密码",
        "Passwords are stored in clear text in sessions.toml." =>
            "密码以明文保存在 sessions.toml 里。",
        "Show / hide the password" => "显示/隐藏密码",
        "Private key (.pem / id_*)" => "私钥文件 (.pem / id_*)",
        "Select a private key" => "选择私钥文件",
        "Authentication" => "认证",
        "Terminal type (TERM)" => "终端类型 (TERM)",
        "Window size" => "窗口大小",
        "Keepalive (seconds, 0 = off)" => "保活间隔（秒，0 表示关闭）",
        "Run command instead of shell" => "运行命令而非 shell",
        "Execute script on start" => "启动时执行脚本",
        "SFTP browser" => "SFTP 浏览器",
        "optional - groups sessions in the sidebar" => "可选——用于在侧边栏中分组会话",
        "leave empty to be asked on connect" => "留空则在连接时询问",
        "+ Add a tunnel" => "+ 添加隧道",
        "Local (L): listen here, forward to the remote target.\nRemote (R): listen on the server, forward back here.\nDynamic (D): SOCKS5 proxy on the local port." =>
            "本地 (L)：在本机监听并转发到远程目标。\n远程 (R)：在服务器上监听并转发回本机。\n动态 (D)：在本机端口提供 SOCKS5 代理。",

        // --- host key -----------------------------------------------------
        "The server's identity has not been verified yet." => "服务器身份尚未验证。",
        "The host key changed since the last connection." => "主机密钥与上次连接时不同。",
        "This can mean a man-in-the-middle attack. Only accept the new key if you\nexpect the server to have been reinstalled." =>
            "这可能意味着存在中间人攻击。仅当您确认服务器已重装时才接受新密钥。",

        // --- prompts ------------------------------------------------------
        "Password for {0}" => "{0} 的密码",
        "Passphrase for {0}" => "{0} 的私钥口令",
        "Two-factor authentication - {0}" => "双因素认证 - {0}",
        "The private key {0} is encrypted." => "私钥 {0} 已加密。",
        "Wrong passphrase." => "口令错误。",
        "Access denied, try again." => "验证失败，请重试。",
        "Close this session?" => "关闭此会话？",
        "Close these sessions?" => "关闭这些会话？",
        "Close {0} tabs and disconnect their active connections?" => "关闭 {0} 个标签页并断开其中仍在运行的连接？",
        "The connection is still open. Close the tab anyway?" =>
            "连接仍处于打开状态，确定要关闭标签页吗？",

        // --- browser ------------------------------------------------------
        "Edit text" => "文本编辑",
        "Text editor" => "文本编辑器",
        "Markdown source" => "Markdown 源码",
        "Live preview" => "实时预览",
        "Save" => "保存",
        "Save and upload (Ctrl+S)" => "保存并上传（Ctrl+S）",
        "Saving and uploading…" => "正在保存并上传…",
        "Downloading to local cache…" => "正在下载到本地缓存…",
        "Unsaved changes" => "有未保存的修改",
        "Synchronized with server" => "已同步到服务器",
        "Save changes and upload before closing?" => "关闭前是否保存修改并上传到服务器？",
        "Save and close" => "保存并关闭",
        "Discard changes" => "放弃修改",
        "This file contains binary data and cannot be edited as text." => "文件包含二进制数据，无法作为文本编辑。",
        "Only UTF-8 text files are supported." => "目前仅支持 UTF-8 编码的文本文件。",
        "Only regular files can be edited as text." => "只能对普通文件进行文本编辑。",
        "Text editing is limited to files up to 8 MiB." => "文本编辑支持最大 8 MiB 的文件。",
        "Filter by name" => "按名称筛选",
        "Back to the previous folder" => "返回上一个文件夹",
        "Forward to the next folder" => "前往下一个文件夹",
        "Parent folder" => "上级文件夹",
        "Clear the path" => "清空路径",
        "New remote folder" => "新建远程文件夹",
        "Open the local folder in Explorer" => "在资源管理器中打开本地文件夹",
        "Download" => "下载",
        "Upload" => "上传",
        "Download the selected remote item" => "下载所选远程项目",
        "Upload the selected local item" => "上传所选本地项目",
        "Rename the selected item" => "重命名所选项目",
        "Delete the selected item" => "删除所选项目",
        "not a folder: {0}" => "不是文件夹：{0}",
        "Upload file" => "上传文件",
        "Select files to upload" => "选择要上传的文件",
        "Choose where to save {0}" => "选择保存 {0} 的位置",
        "upload failed: {0}" => "上传失败：{0}",
        "download failed: {0}" => "下载失败：{0}",
        "create folder failed: {0}" => "新建文件夹失败：{0}",
        "+{0} more" => "还有 {0} 项",

        // --- properties --------------------------------------------------
        "Properties" => "属性",
        "{0} - Properties" => "{0} 属性",
        "Type" => "类型",
        "Location" => "位置",
        "File" => "文件",
        "Symbolic link" => "符号链接",
        "Special file" => "特殊文件",
        "Created" => "创建时间",
        "Accessed" => "访问时间",
        "Owner" => "所有者",
        "Group" => "组",
        "Others" => "其他人",
        "Permissions" => "权限",
        "Octal" => "八进制",
        "Read only" => "只读",
        "Apply" => "应用",
        "Loading" => "读取中",
        "Permissions updated" => "权限已更新",
        "Use one to four octal digits." => "请输入 1-4 位八进制数字。",
        "This file system has no permission bits." => "此文件系统没有权限位。",
        "On the server it is {0} ({1})" => "服务器上的权限为 {0}（{1}）",
        "Permissions are set with a single SFTP request." => "权限通过一次 SFTP 请求完成设置。",
        "The server reports a birth time only when it can." => "只有服务器允许时才能读到创建时间。",
        "Cancel this transfer" => "取消该传输",

        // --- transfers ----------------------------------------------------
        "No transfers." => "没有传输任务。",
        "Nothing queued. Fill in the remote and local paths in the session properties." =>
            "队列为空。请在会话属性中填写远程路径和本地路径。",
        "queued" => "排队中",
        "transferring" => "传输中",
        "done" => "已完成",
        "cancelled" => "已取消",
        "failed: {0}" => "失败：{0}",
        "{0} transfer(s)" => "{0} 个传输任务",

        // --- status bar / monitor ----------------------------------------
        "connecting..." => "正在连接...",
        "connected" => "已连接",
        "closed" => "已断开",
        "exit code {0}" => "退出码 {0}",
        "The connection was closed" => "连接已断开",
        "The session ended - exit code {0}" => "会话已结束，退出码 {0}",
        "The shell has exited" => "Shell 已退出",
        "reading server stats…" => "正在读取服务器状态…",
        "Logged-in accounts" => "已登录账户",
        "Uptime" => "运行时间",
        "Sent since the previous sample" => "自上次采样以来发送",
        "Received since the previous sample" => "自上次采样以来接收",
        "CPU {0}%" => "CPU {0}%",
        "{0}% of RAM in use" => "内存使用率 {0}%",
        "{0} tunnel(s)" => "{0} 个隧道",
        "SFTP browser - {0}" => "SFTP 浏览器 - {0}",
        "Swap in use" => "已用交换空间",

        // --- settings -----------------------------------------------------
        "Colour scheme" => "配色方案",
        "Palette: {0}" => "配色：{0}",
        "Terminal font size" => "终端字号",
        "LOCAL" => "\u{672c}\u{5730}",
        "Double-click to connect" => "\u{53cc}\u{51fb}\u{8fde}\u{63a5}",
        "Font size" => "\u{5b57}\u{53f7}",
        "Line spacing" => "\u{884c}\u{8ddd}",
        "Extra air between terminal rows. Larger values suit Chinese." =>
            "\u{7ec8}\u{7aef}\u{6bcf}\u{884c}\u{6587}\u{5b57}\u{4e0a}\u{4e0b}\u{7684}\u{989d}\u{5916}\u{7559}\u{767d}\u{ff0c}\u{4e2d}\u{6587}\u{8f83}\u{591a}\u{65f6}\u{53ef}\u{9002}\u{5f53}\u{52a0}\u{5927}",
        "Scrollback lines" => "回滚行数",
        "Keepalive" => "保活",

        "Configuration sync" => "配置同步",
        "Manage configuration sync" => "管理配置同步",
        "Sync an encrypted snapshot through your Dropbox account. No server or shared folder is required." =>
            "通过 Dropbox 账号同步加密快照，无需搭建服务或挂载共享文件夹。",
        "Connect Dropbox" => "连接 Dropbox",
        "Dropbox not connected" => "未连接 Dropbox",
        "Dropbox connected" => "已连接 Dropbox",
        "Authorize Dropbox again" => "重新授权 Dropbox",
        "Authorize the same Dropbox account, or disconnect this computer before switching accounts." =>
            "请授权同一个 Dropbox 账号。若要切换账号，请先断开此电脑。",
        "Disconnect this computer" => "断开此电脑",
        "Approve access in your browser, then paste the Dropbox authorization code here." =>
            "请在浏览器中同意授权，再将 Dropbox 显示的授权码粘贴到这里。",
        "Finish connecting" => "完成连接",
        "Dropbox sync is not configured in this build." => "此版本尚未启用 Dropbox 同步。",
        "Could not start Dropbox authorization." => "无法启动 Dropbox 授权。",
        "Dropbox authorization failed or expired. Authorize Dropbox again." => "Dropbox 授权失败或已过期，请重新授权。",
        "Could not access Dropbox authorization in the system credential store." =>
            "无法访问系统凭据库中的 Dropbox 授权，请检查凭据库或重新连接。",
        "Could not connect to Dropbox. Check your internet connection." => "无法连接 Dropbox，请检查网络。",
        "Dropbox returned an invalid response." => "Dropbox 返回了无效的响应。",
        "Dropbox did not allow this action. Check the account and app permissions." =>
            "Dropbox 拒绝了此操作，请检查账号和应用权限。",
        "Dropbox is busy. Try again shortly." => "Dropbox 繁忙，请稍后重试。",
        "Dropbox returned HTTP {0}." => "Dropbox 返回 HTTP {0}。",
        "Sync password" => "同步密码",
        "Confirm password for first publish" => "首次发布请确认同步密码",
        "Pull and preview" => "拉取并预览",
        "Publish snapshot" => "发布快照",
        "Sessions: {0} new, {1} matched, {2} conflicts skipped." =>
            "会话：新增 {0} 个，匹配 {1} 个，跳过 {2} 个冲突项。",
        "Applying replaces portable preferences and merges sessions. No local sessions are deleted." =>
            "应用后会覆盖可同步的偏好设置并合并会话，不会删除本机会话。",
        "Connection passwords, private keys, local paths and permissions stay on this computer." =>
            "连接密码、私钥、本机路径和权限设置仅保留在本机。",
        "Synced configuration applied." => "已应用同步配置。",
        "Choose local encryption" => "设置本机会话加密",
        "Choose how to store new sessions on this computer before applying." =>
            "应用前请选择是否加密保存在本机的新会话。",
        "Snapshot published. You can now pull it on another computer." =>
            "已发布快照，现在可以在另一台电脑上拉取。",
        "Unlock saved sessions or resolve the storage error before syncing." =>
            "请先解锁已保存的会话，或解决存储错误后再同步。",
        "No sync snapshot in Dropbox. Publish one from another computer first." =>
            "Dropbox 中还没有同步快照，请先在另一台电脑发布。",
        "The cloud snapshot changed. Pull and apply it before publishing." =>
            "云端快照已变更，请先拉取并应用，再发布。",
        "Use at least 12 characters for the sync password." => "同步密码至少需要 12 个字符。",
        "Incorrect sync password or unreadable snapshot." => "同步密码错误，或快照无法读取。",
        "Invalid sync snapshot." => "同步快照无效。",
        "Unsupported sync snapshot version." => "不支持此同步快照版本。",
        "The sync snapshot is too large." => "同步快照过大。",
        "Sync worker stopped unexpectedly." => "同步任务意外停止。",
        "Could not sync: {0}" => "同步失败：{0}",

        // --- online updates ----------------------------------------------
        "Updates" => "更新",
        "Check for updates..." => "检查更新…",
        "Check GitHub for a newer version" => "向 GitHub 检查新版本",
        "Checked when ImGoSSH starts and again every six hours." =>
            "启动时检查一次，运行期间每六小时再检查一次。",
        "Last checked: {0}" => "上次检查：{0}",
        "Never checked" => "尚未检查过",
        "New version {0}" => "新版本 {0}",
        "Update available" => "发现新版本",
        "Click to see what is new" => "点击查看更新内容",
        "Click to watch the download" => "点击查看下载进度",
        "Click to watch the update" => "点击查看更新进度",
        "Downloading {0}%" => "下载中 {0}%",
        "Restart to finish" => "重启完成更新",
        "The new version is installed" => "新版本已经装好，重启即可生效",
        "Finish or cancel the transfers first" => "请先结束或取消传输任务",
        "Software update" => "软件更新",
        "Current version" => "当前版本",
        "Newest version" => "最新版本",
        "Checking GitHub..." => "正在检查 GitHub…",
        "not checked yet" => "尚未检查",
        "This build is already the newest one." => "当前已经是最新版本。",
        "No package for this platform was published." => "这个版本没有发布适合当前平台的安装包。",
        "Published {0}" => "发布于 {0}",
        "Install location: {0}" => "安装目录：{0}",
        "{0} left" => "剩余 {0}",
        "What is new" => "更新内容",
        "No release notes were published." => "这个版本没有填写发布说明。",
        "Checksum verified" => "SHA-256 校验通过",
        "This package has no published checksum." => "这个安装包没有公开的 SHA-256 校验值。",
        "Checking the checksum" => "正在校验 SHA-256",
        "Installing the update" => "正在安装更新",
        "ImGoSSH has to start again before the new version runs." =>
            "需要重新启动 ImGoSSH，新版本才会生效。",
        "{0} file(s) replaced" => "已替换 {0} 个文件",
        "Could not replace: {0}" => "未能替换：{0}",
        "Update now" => "立即更新",
        "Check now" => "立即检查",
        "Restart now" => "立即重启",
        "Open release page" => "打开发布页",
        "Skip this version" => "跳过这个版本",
        "Stop announcing it until a newer one appears" => "在更新的版本发布之前不再提示",
        "Later" => "稍后",
        "Retry" => "重试",
        "Working..." => "处理中…",
        "Could not reach GitHub" => "无法连接 GitHub",
        "GitHub answered" => "GitHub 返回错误",
        "GitHub is answering too many requests right now" =>
            "GitHub 暂时限制了请求次数，请稍后再试",
        "No published release was found" => "没有找到已发布的版本",
        "The release list could not be read" => "无法解析版本信息",
        "The update could not start" => "更新任务无法启动",
        "The download failed" => "下载失败",
        "The download stopped" => "下载中断",
        "The download stopped halfway through" => "下载没有完成",
        "The download did not match the published checksum" =>
            "下载内容与发布的 SHA-256 校验值不一致",
        "This package cannot be unpacked" => "无法解开这个安装包",
        "The package could not be unpacked" => "安装包内容已损坏",
        "The package does not hold a build of this program" => "安装包里没有当前程序的新版本",
        "The running program could not be replaced" => "正在运行的 ImGoSSH 没能被替换",
        "Could not install" => "安装失败",

        // --- about / welcome ---------------------------------------------
        "SSH / SFTP / SCP workstation written in Rust." =>
            "使用 Rust 编写的 SSH / SFTP / SCP 工作站。",
        "Terminal, file browser and tunnels in one native app." =>
            "终端、文件浏览器与隧道，集成在一个原生应用里。",
        "Terminal: vt100 + ConPTY" => "终端：vt100 + ConPTY",
        "Transport: russh (SSH2) + russh-sftp" => "传输层：russh (SSH2) + russh-sftp",
        "UI: egui / eframe" => "界面：egui / eframe",
        "Settings: {0}" => "设置目录：{0}",
        "ImGoSSH {0}" => "ImGoSSH {0}",
        "{0} (copy)" => "{0} 副本",

        "New local terminal\tCtrl+Shift+T" => "新建本地终端\tCtrl+Shift+T",
        "New SSH session...\tCtrl+Shift+N" => "新建 SSH 会话...\tCtrl+Shift+N",
        "Close tab\tCtrl+Shift+W" => "关闭标签页\tCtrl+Shift+W",
        "Scroll to bottom" => "滚动到底部",
        "Tunnel" => "隧道",
        "Advanced SSH settings" => "高级 SSH 设置",
        "Reverse workspace" => "反向工作区",
        "Mounted {0}:{1}" => "已挂载 {0}:{1}",
        "Run on client" => "在本机运行",
        "Command" => "命令",
        "Working directory (relative to shared folder)" => "工作目录（相对于共享目录）",
        "Timeout (seconds)" => "超时（秒）",
        "Run" => "运行",
        "Close" => "关闭",
        "Output" => "输出",
        "Errors" => "错误",
        "starting..." => "正在启动…",
        "Copy server setup command" => "复制服务器端配置命令",
        "Share a local directory with the server" => "向服务器共享本机目录",
        "Local workspace directory" => "本机工作区目录",
        "Allow file modifications" => "允许修改文件",
        "Allow programs to run on this computer" => "允许在本机运行程序",
        "Programs run with your account permissions and may access files outside this directory." => "程序使用当前账户权限运行，可能访问此目录以外的文件。",
        "Server port (0 = automatic)" => "服务器端口（0 = 自动分配）",
        "After connecting, copy the server setup command above the terminal to access files, run programs and inspect logs." => "连接后，复制终端上方的服务器端配置命令，即可访问文件、运行程序并查看日志。",
        "Directory mappings (client → server)" => "目录映射（客户端 → 服务器）",
        "+ Add directory mapping" => "+ 添加目录映射",
        "Remove" => "移除",
        "{0} mounts" => "{0} 个挂载",
        "Mount directories on the server" => "在服务器上挂载目录",
        "Requires sshfs and FUSE on the Linux server, and SSH remote forwarding." => "需要 Linux 服务器安装 sshfs/FUSE，并允许 SSH 远程转发。",
        "Host key" => "主机密钥",
        "Keep it in the session list" => "保存到会话列表",
        "Open the tunnels when the session starts" => "会话启动时打开这些隧道",
        "Use ssh-agent / Pageant" => "使用 ssh-agent / Pageant",
        "Open the file browser with this session" => "随此会话打开文件浏览器",
        "Blinking cursor" => "光标闪烁",
        "Copy on select" => "选中即复制",
        "Open the SFTP browser with new sessions" => "新会话自动打开 SFTP 浏览器",
        "Show live server stats in the status bar" => "在状态栏显示服务器实时状态",
        "Ask before closing a live tab" => "关闭活动标签页前询问",
        "Save passwords in sessions.toml" => "将密码保存到 sessions.toml",
        "Rename folder" => "重命名文件夹",
        "Show the sidebar" => "显示侧边栏",
        "Show the toolbar" => "显示工具栏",
        "Show the status bar" => "显示状态栏",
        "\u{1f4e4} Transfers" => "\u{1f4e4} \u{4f20}\u{8f93}",
        "\u{2699} Settings" => "\u{2699} \u{8bbe}\u{7f6e}",
        "\u{25b6} Local" => "\u{25b6} \u{672c}\u{5730}",
        "\u{25b6} New local terminal" => "\u{25b6} \u{65b0}\u{5efa}\u{672c}\u{5730}\u{7ec8}\u{7aef}",
        "\u{1f5a5} New SSH session" => "\u{1f5a5} \u{65b0}\u{5efa} SSH \u{4f1a}\u{8bdd}",
        "{0} saved session(s) - double-click one in the sidebar to connect." =>
            "{0} \u{4e2a}\u{5df2}\u{4fdd}\u{5b58}\u{4f1a}\u{8bdd}\u{2014}\u{2014}\u{53cc}\u{51fb}\u{5de6}\u{4fa7}\u{4f1a}\u{8bdd}\u{5373}\u{53ef}\u{8fde}\u{63a5}\u{3002}",
        "{0} free of {1} ({2}% used)" =>
            "{1} \u{4e2d}\u{5269}\u{4f59} {0}\u{ff08}\u{5df2}\u{7528} {2}%\u{ff09}",

        // --- the redesigned shell ---------------------------------------
        "A local shell tab, ready in a blink." => "\u{672c}\u{5730}\u{7ec8}\u{7aef}\u{6807}\u{7b7e}\u{9875}\u{ff0c}\u{70b9}\u{4e00}\u{4e0b}\u{5c31}\u{597d}\u{3002}",
        "Password, key or agent - the SFTP pane follows." => "\u{5bc6}\u{7801}\u{3001}\u{5bc6}\u{94a5}\u{6216}\u{4ee3}\u{7406}\u{ff0c}\u{53ef}\u{8fde}\u{5e26} SFTP \u{9762}\u{677f}\u{3002}",
        "Theme, colours, fonts and session defaults." => "\u{4e3b}\u{9898}\u{3001}\u{914d}\u{8272}\u{3001}\u{5b57}\u{4f53}\u{4e0e}\u{4f1a}\u{8bdd}\u{9ed8}\u{8ba4}\u{503c}\u{3002}",
        "Ctrl+Shift+T new terminal - Ctrl+Shift+N new session - Ctrl+Shift+B file browser" =>
            "Ctrl+Shift+T \u{65b0}\u{5efa}\u{7ec8}\u{7aef} \u{b7} Ctrl+Shift+N \u{65b0}\u{5efa}\u{4f1a}\u{8bdd} \u{b7} Ctrl+Shift+B \u{6587}\u{4ef6}\u{6d4f}\u{89c8}\u{5668}",
        "Write the session to the log" => "\u{5c06}\u{4f1a}\u{8bdd}\u{5199}\u{5165}\u{65e5}\u{5fd7}",
        "Terminal colour scheme" => "\u{7ec8}\u{7aef}\u{914d}\u{8272}\u{65b9}\u{6848}",
        "New {0} session" => "\u{65b0}\u{5efa} {0} \u{4f1a}\u{8bdd}",
        "\u{2315} Search sessions" => "\u{2315} \u{641c}\u{7d22}\u{4f1a}\u{8bdd}",
        "\u{2315} Filter by name" => "\u{2315} \u{6309}\u{540d}\u{79f0}\u{8fc7}\u{6ee4}",

        // --- a delete the user has to confirm, and who wrote this ---------
        "Delete this item?" =>
            "\u{786e}\u{5b9a}\u{5220}\u{9664}\u{8be5}\u{6761}\u{76ee}\u{ff1f}",
        "The file will be deleted. This cannot be undone." =>
            "\u{8be5}\u{6587}\u{4ef6}\u{5c06}\u{88ab}\u{5220}\u{9664}\u{ff0c}\u{6b64}\u{64cd}\u{4f5c}\u{65e0}\u{6cd5}\u{64a4}\u{9500}\u{3002}",
        "The folder and everything inside it will be deleted. This cannot be undone." =>
            "\u{8be5}\u{6587}\u{4ef6}\u{5939}\u{53ca}\u{5176}\u{4e2d}\u{7684}\u{5168}\u{90e8}\u{5185}\u{5bb9}\u{90fd}\u{4f1a}\u{88ab}\u{5220}\u{9664}\u{ff0c}\u{6b64}\u{64cd}\u{4f5c}\u{65e0}\u{6cd5}\u{64a4}\u{9500}\u{3002}",
        "Author: {0}" => "\u{4f5c}\u{8005}\u{ff1a}{0}",
        "License: Apache License 2.0" =>
            "\u{5f00}\u{6e90}\u{534f}\u{8bae}\u{ff1a}Apache License 2.0",
        "Free to use, change and redistribute: see the LICENSE file for the full terms." =>
            "\u{53ef}\u{81ea}\u{7531}\u{4f7f}\u{7528}\u{3001}\u{4fee}\u{6539}\u{4e0e}\u{518d}\u{5206}\u{53d1}\u{ff0c}\u{5b8c}\u{6574}\u{6761}\u{6b3e}\u{89c1} LICENSE \u{6587}\u{4ef6}\u{3002}",
        "GitHub repository" => "GitHub \u{4ed3}\u{5e93}",
        _ => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests flip a process-wide switch, so they run as one unit.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn templates_substitute_by_index() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::En);
        assert_eq!(trf("{0} transfer(s)", &[&3]), "3 transfer(s)");
        assert_eq!(
            trf("{0} free of {1} ({2}% used)", &[&"1 G", &"2 G", &"50"]),
            "1 G free of 2 G (50% used)"
        );
        // A stray brace is copied through instead of panicking.
        assert_eq!(trf("literal { } brace", &[]), "literal { } brace");
        assert_eq!(trf("missing {9} arg", &[&"x"]), "missing  arg");
    }

    #[test]
    fn chinese_only_applies_when_selected() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::En);
        assert_eq!(tr("Cancel"), "Cancel");
        set(Lang::Zh);
        assert_eq!(tr("Cancel"), "\u{53d6}\u{6d88}");
        assert_eq!(
            trf("{0} transfer(s)", &[&2]),
            "2 \u{4e2a}\u{4f20}\u{8f93}\u{4efb}\u{52a1}"
        );
        // Unknown strings fall back to English rather than disappearing.
        assert_eq!(tr("Not in the table"), "Not in the table");
        set(Lang::En);
    }

    #[test]
    fn every_translation_is_reachable() {
        let _guard = LOCK.lock().unwrap();
        set(Lang::Zh);
        // A key that maps to itself is a forgotten translation, unless the
        // string is a product name, a protocol or pure punctuation.
        let neutral = [
            "OK", "Go", "SCP", "SFTP", "SSH", "TERM", "ImGoSSH", "Local", "+",
        ];
        for key in [
            "Cancel",
            "Close",
            "Connect",
            "Password",
            "Username",
            "Port",
            "Host",
            "Sessions",
            "Terminal",
            "Transfers",
            "Settings",
            "Configuration sync",
            "Manage configuration sync",
            "Dropbox not connected",
            "Publish snapshot",
            "Pull and preview",
            "Help",
            "Download",
            "Upload",
            "Rename",
            "Delete",
            "Browse",
            "Refresh",
            "Properties",
            "Upload file",
            "Permissions",
            "Created",
            "Fingerprint",
            "Uptime",
            // Strings whose wording changed, so a key drifting away from its
            // entry would silently show English in a Chinese interface.
            "Passwords are stored in clear text in sessions.toml.",
            "Terminal, file browser and tunnels in one native app.",
            // What a session that has ended says about itself.
            "Reopen",
            "The connection was closed",
            "The session ended - exit code {0}",
            "The shell has exited",
            // What the online updater says, in the bar and in its window.
            "Check for updates...",
            "New version {0}",
            "Software update",
            "Update now",
            "Skip this version",
            "Restart to finish",
            "Checked when ImGoSSH starts and again every six hours.",
            "The download did not match the published checksum",
        ] {
            if neutral.contains(&key) {
                continue;
            }
            assert_ne!(tr(key), key, "{key:?} has no Chinese translation");
        }
        set(Lang::En);
    }

    #[test]
    fn language_codes_round_trip() {
        assert_eq!(Lang::parse("zh-CN"), Some(Lang::Zh));
        assert_eq!(Lang::parse(" EN "), Some(Lang::En));
        assert_eq!(Lang::parse("auto"), None);
        assert_eq!(Lang::Zh.code(), "zh");
        assert_eq!(Lang::parse(Lang::Zh.code()), Some(Lang::Zh));
    }
}
