use crate::i18n::locale::Locale;
use crate::i18n::normalize_translation;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Upper bound for a locale pack. Embedded translations are tiny; this leaves
/// ample room for a community pack while preventing a malformed or hostile
/// file from turning into an unbounded allocation.
pub const MAX_LOCALE_FILE_BYTES: u64 = 256 * 1024;
const MAX_LOCALE_DEPTH: usize = 16;
const MAX_LOCALE_KEYS: usize = 4096;
const MAX_LOCALE_KEY_BYTES: usize = 256;
const MAX_LOCALE_VALUE_BYTES: usize = 16 * 1024;

/// Optional directory of validated `<locale>.json` overlays.
///
/// Invalid, oversized, or unknown files are ignored so the embedded English
/// catalog remains a safe fallback.
pub const LOCALES_DIR_ENV: &str = "CODENESS_LOCALES_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleLoadIssue {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct TranslationData {
    data: HashMap<String, Value>,
}

impl TranslationData {
    fn new() -> Self {
        Self {
            data: HashMap::new(),
        }
    }

    fn insert_locale(&mut self, locale: Locale, translations: Value) {
        let key = locale.code().to_string();
        self.data.insert(key, translations);
    }

    fn get(&self, locale: Locale, key: &str) -> Option<String> {
        let locale_key = locale.code();
        let normalized_key = crate::i18n::normalize_translation(key);
        self.data.get(locale_key).and_then(|locale_data| {
            let mut current = locale_data;
            for part in normalized_key.split('.') {
                current = current.as_object()?.get(part)?;
            }
            current.as_str().map(|s| s.to_string())
        })
    }

    fn merge_locale(&mut self, locale: Locale, overlay: Value) -> Result<()> {
        let key = locale.code().to_string();
        match self.data.get_mut(&key) {
            Some(existing) => merge_value(existing, overlay),
            None => {
                self.data.insert(key, overlay);
            }
        }
        Ok(())
    }

    fn apply_locale_bytes(&mut self, locale: Locale, bytes: &[u8]) -> Result<()> {
        let overlay = parse_locale_pack(bytes)?;
        self.merge_locale(locale, overlay)
    }
}

fn merge_value(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => merge_value(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Parse and normalize one locale pack without mutating any catalog.
///
/// The file must be a UTF-8 JSON object whose leaves are strings. A single
/// malformed leaf rejects the whole pack rather than leaving a half-applied
/// catalog, and all accepted strings are NFC-normalized and stripped of
/// terminal/bidi controls.
pub fn parse_locale_pack(bytes: &[u8]) -> Result<Value> {
    if bytes.len() as u64 > MAX_LOCALE_FILE_BYTES {
        bail!(
            "locale file is {} bytes; limit is {} bytes",
            bytes.len(),
            MAX_LOCALE_FILE_BYTES
        );
    }
    let value: Value = serde_json::from_slice(bytes).context("invalid locale JSON")?;
    if !value.is_object() {
        bail!("locale file root must be a JSON object");
    }
    let mut entries = 0usize;
    let normalized = normalize_pack_value(&value, 0, &mut entries)?;
    Ok(normalized)
}

fn normalize_pack_value(value: &Value, depth: usize, entries: &mut usize) -> Result<Value> {
    if depth > MAX_LOCALE_DEPTH {
        bail!("locale nesting exceeds {MAX_LOCALE_DEPTH} levels");
    }
    match value {
        Value::Object(map) => {
            let mut normalized = serde_json::Map::new();
            for (key, value) in map {
                if key.is_empty() {
                    bail!("locale keys must not be empty");
                }
                if key.len() > MAX_LOCALE_KEY_BYTES {
                    bail!("locale key is longer than {MAX_LOCALE_KEY_BYTES} bytes");
                }
                if key.contains('.') {
                    bail!("locale key segment {key:?} must not contain '.'");
                }
                if key.chars().any(is_terminal_or_bidi_control) {
                    bail!("locale key contains terminal or bidi controls");
                }
                let key = normalize_translation(key);
                if key.is_empty() {
                    bail!("locale keys must not be empty after normalization");
                }
                *entries += 1;
                if *entries > MAX_LOCALE_KEYS {
                    bail!("locale pack exceeds {MAX_LOCALE_KEYS} keys");
                }
                normalized.insert(key, normalize_pack_value(value, depth + 1, entries)?);
            }
            Ok(Value::Object(normalized))
        }
        Value::String(text) => {
            if text.len() > MAX_LOCALE_VALUE_BYTES {
                bail!("locale value is longer than {MAX_LOCALE_VALUE_BYTES} bytes");
            }
            Ok(Value::String(normalize_translation(text)))
        }
        _ => bail!("locale leaves must be strings or nested objects"),
    }
}

fn is_terminal_or_bidi_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

#[derive(Clone)]
pub struct TranslationLoader {
    data: Arc<TranslationData>,
}

impl TranslationLoader {
    pub fn new() -> Result<Self> {
        let mut loader = Self::builtin();
        if let Some(dir) = std::env::var_os(LOCALES_DIR_ENV) {
            loader.load_overlay_dir(Path::new(&dir));
        }
        Ok(loader)
    }

    pub fn builtin() -> Self {
        static BUILTINS: OnceLock<TranslationData> = OnceLock::new();
        Self {
            data: Arc::new(
                BUILTINS
                    .get_or_init(|| {
                        let mut data = TranslationData::new();
                        data.insert_locale(Locale::English, Self::english_translations());
                        data.insert_locale(Locale::ChineseSimplified, Self::chinese_translations());
                        data.insert_locale(Locale::Japanese, Self::japanese_translations());
                        data.insert_locale(Locale::Spanish, Self::spanish_translations());
                        data
                    })
                    .clone(),
            ),
        }
    }

    pub fn get(&self, locale: Locale, key: &str) -> Option<String> {
        self.data.get(locale, key)
    }

    /// Merge one validated JSON pack into a locale.
    pub fn apply_locale_bytes(&mut self, locale: Locale, bytes: &[u8]) -> Result<()> {
        Arc::make_mut(&mut self.data).apply_locale_bytes(locale, bytes)
    }

    /// Merge one locale file, rejecting oversized files before reading them.
    pub fn apply_locale_file(&mut self, locale: Locale, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to read locale file {}", path.display()))?;
        let metadata = file
            .metadata()
            .with_context(|| format!("failed to stat locale file {}", path.display()))?;
        if !metadata.is_file() {
            bail!("locale file {} is not a regular file", path.display());
        }
        let bytes =
            Self::read_locale_file_bytes_from_reader(file, metadata.len(), MAX_LOCALE_FILE_BYTES)
                .with_context(|| format!("failed to read locale file {}", path.display()))?;
        self.apply_locale_bytes(locale, &bytes)
    }

    fn read_locale_file_bytes_from_reader(
        mut reader: impl Read,
        initial_len: u64,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        if initial_len > max_bytes {
            bail!("locale file is {initial_len} bytes; limit is {max_bytes} bytes");
        }
        let capacity = usize::try_from(initial_len.min(max_bytes)).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        reader
            .by_ref()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .context("failed while reading locale file")?;
        if bytes.len() as u64 > max_bytes {
            bail!("locale file is larger than {max_bytes} bytes");
        }
        Ok(bytes)
    }

    /// Load every recognized `<locale>.json` in a directory.
    ///
    /// The returned issues are informational: valid files still apply, while a
    /// malformed file is skipped and the embedded catalog remains available.
    pub fn load_overlay_dir(&mut self, dir: &Path) -> Vec<LocaleLoadIssue> {
        let mut issues = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                issues.push(LocaleLoadIssue {
                    path: dir.to_path_buf(),
                    message: format!("failed to read locale directory: {error}"),
                });
                return issues;
            }
        };

        let mut paths = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            })
            .collect::<Vec<_>>();
        paths.sort();

        for path in paths {
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Ok(locale) = stem.parse::<Locale>() else {
                continue;
            };
            if let Err(error) = self.apply_locale_file(locale, &path) {
                issues.push(LocaleLoadIssue {
                    path,
                    message: error.to_string(),
                });
            }
        }
        issues
    }

    /// A fresh built-in loader with one overlay applied.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_locale_bytes(locale: Locale, bytes: &[u8]) -> Result<Self> {
        let mut loader = Self::builtin();
        loader.apply_locale_bytes(locale, bytes)?;
        Ok(loader)
    }

    fn english_translations() -> Value {
        json!({
            "app": {
                "title": "Claude Code",
                "description": "AI-powered development environment"
            },
            "menu": {
                "file": "File",
                "edit": "Edit",
                "view": "View",
                "help": "Help",
                "settings": "Settings",
                "language": "Language"
            },
            "dialog": {
                "confirm": "Confirm",
                "cancel": "Cancel",
                "ok": "OK",
                "yes": "Yes",
                "no": "No",
                "close": "Close"
            },
            "messages": {
                "welcome": "Welcome to Claude Code",
                "loading": "Loading...",
                "error": "Error",
                "success": "Success",
                "warning": "Warning",
                "info": "Information"
            },
            "auth": {
                "login": "Login",
                "logout": "Logout",
                "signin": "Sign In",
                "signout": "Sign Out",
                "password": "Password",
                "email": "Email",
                "remember_me": "Remember me"
            },
            "session": {
                "new_session": "New Session",
                "open_session": "Open Session",
                "close_session": "Close Session",
                "save_session": "Save Session",
                "unsaved_changes": "You have unsaved changes"
            },
            "time": {
                "just_now": "Just now",
                "one_minute_ago": "1 minute ago",
                "minutes_ago": "{minutes} minutes ago",
                "one_hour_ago": "1 hour ago",
                "hours_ago": "{hours} hours ago",
                "one_day_ago": "1 day ago",
                "days_ago": "{days} days ago"
            },
            "language": {
                "current": "UI language: {locale} ({code})",
                "source": "Source: {source}",
                "available": "Available: {locales}",
                "changed": "UI language set to {locale} ({code})."
            }
        })
    }

    fn chinese_translations() -> Value {
        json!({
            "app": {
                "title": "Claude Code",
                "description": "AI 驱动的开发环境"
            },
            "menu": {
                "file": "文件",
                "edit": "编辑",
                "view": "查看",
                "help": "帮助",
                "settings": "设置",
                "language": "语言"
            },
            "dialog": {
                "confirm": "确认",
                "cancel": "取消",
                "ok": "确定",
                "yes": "是",
                "no": "否",
                "close": "关闭"
            },
            "messages": {
                "welcome": "欢迎来到 Claude Code",
                "loading": "加载中...",
                "error": "错误",
                "success": "成功",
                "warning": "警告",
                "info": "信息"
            },
            "auth": {
                "login": "登录",
                "logout": "登出",
                "signin": "登录",
                "signout": "登出",
                "password": "密码",
                "email": "邮箱",
                "remember_me": "记住我"
            },
            "session": {
                "new_session": "新建会话",
                "open_session": "打开会话",
                "close_session": "关闭会话",
                "save_session": "保存会话",
                "unsaved_changes": "您有未保存的更改"
            },
            "time": {
                "just_now": "刚刚",
                "one_minute_ago": "1 分钟前",
                "minutes_ago": "{minutes} 分钟前",
                "one_hour_ago": "1 小时前",
                "hours_ago": "{hours} 小时前",
                "one_day_ago": "1 天前",
                "days_ago": "{days} 天前"
            },
            "language": {
                "current": "界面语言：{locale}（{code}）",
                "source": "来源：{source}",
                "available": "可用语言：{locales}",
                "changed": "界面语言已设置为 {locale}（{code}）。"
            }
        })
    }

    fn japanese_translations() -> Value {
        json!({
            "app": {
                "title": "Claude Code",
                "description": "AI駆動の開発環境"
            },
            "menu": {
                "file": "ファイル",
                "edit": "編集",
                "view": "表示",
                "help": "ヘルプ",
                "settings": "設定",
                "language": "言語"
            },
            "dialog": {
                "confirm": "確認",
                "cancel": "キャンセル",
                "ok": "OK",
                "yes": "はい",
                "no": "いいえ",
                "close": "閉じる"
            },
            "messages": {
                "welcome": "Claude Codeへようこそ",
                "loading": "読み込み中...",
                "error": "エラー",
                "success": "成功",
                "warning": "警告",
                "info": "情報"
            },
            "auth": {
                "login": "ログイン",
                "logout": "ログアウト",
                "signin": "サインイン",
                "signout": "サインアウト",
                "password": "パスワード",
                "email": "メール",
                "remember_me": "記憶しておく"
            },
            "session": {
                "new_session": "新しいセッション",
                "open_session": "セッションを開く",
                "close_session": "セッションを閉じる",
                "save_session": "セッションを保存",
                "unsaved_changes": "保存されていない変更があります"
            },
            "time": {
                "just_now": "たった今",
                "one_minute_ago": "1分前",
                "minutes_ago": "{minutes}分前",
                "one_hour_ago": "1時間前",
                "hours_ago": "{hours}時間前",
                "one_day_ago": "1日前",
                "days_ago": "{days}日前"
            },
            "language": {
                "current": "UI 言語: {locale} ({code})",
                "source": "取得元: {source}",
                "available": "利用可能: {locales}",
                "changed": "UI 言語を {locale} ({code}) に設定しました。"
            }
        })
    }

    fn spanish_translations() -> Value {
        json!({
            "app": {
                "title": "Claude Code",
                "description": "Entorno de desarrollo impulsado por IA"
            },
            "menu": {
                "file": "Archivo",
                "edit": "Editar",
                "view": "Ver",
                "help": "Ayuda",
                "settings": "Configuración",
                "language": "Idioma"
            },
            "dialog": {
                "confirm": "Confirmar",
                "cancel": "Cancelar",
                "ok": "Aceptar",
                "yes": "Sí",
                "no": "No",
                "close": "Cerrar"
            },
            "messages": {
                "welcome": "Bienvenido a Claude Code",
                "loading": "Cargando...",
                "error": "Error",
                "success": "Éxito",
                "warning": "Advertencia",
                "info": "Información"
            },
            "auth": {
                "login": "Iniciar sesión",
                "logout": "Cerrar sesión",
                "signin": "Registrarse",
                "signout": "Cerrar sesión",
                "password": "Contraseña",
                "email": "Correo electrónico",
                "remember_me": "Recuérdame"
            },
            "session": {
                "new_session": "Nueva sesión",
                "open_session": "Abrir sesión",
                "close_session": "Cerrar sesión",
                "save_session": "Guardar sesión",
                "unsaved_changes": "Tienes cambios sin guardar"
            },
            "time": {
                "just_now": "Justo ahora",
                "one_minute_ago": "Hace 1 minuto",
                "minutes_ago": "Hace {minutes} minutos",
                "one_hour_ago": "Hace 1 hora",
                "hours_ago": "Hace {hours} horas",
                "one_day_ago": "Hace 1 día",
                "days_ago": "Hace {days} días"
            },
            "language": {
                "current": "Idioma de la interfaz: {locale} ({code})",
                "source": "Origen: {source}",
                "available": "Disponibles: {locales}",
                "changed": "Idioma de la interfaz establecido en {locale} ({code})."
            }
        })
    }
}

impl Default for TranslationLoader {
    fn default() -> Self {
        Self::new().unwrap_or_else(|_| Self::builtin())
    }
}

#[cfg(test)]
mod bounded_locale_read_tests {
    use super::{MAX_LOCALE_FILE_BYTES, TranslationLoader};
    use crate::i18n::locale::Locale;
    use std::io::{self, Cursor, Read};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountingReader {
        cursor: Cursor<Vec<u8>>,
        reads: Arc<AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.cursor.read(buffer)?;
            self.reads.fetch_add(read, Ordering::Relaxed);
            Ok(read)
        }
    }

    #[test]
    fn locale_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let exact =
            TranslationLoader::read_locale_file_bytes_from_reader(Cursor::new(vec![b'x'; 4]), 4, 4)
                .expect("exact locale limit");
        assert_eq!(exact.len(), 4);

        let error =
            TranslationLoader::read_locale_file_bytes_from_reader(Cursor::new(vec![b'x'; 5]), 4, 4)
                .expect_err("one byte over locale limit");
        assert!(error.to_string().contains("larger than 4"));
    }

    #[test]
    fn locale_file_uses_the_handle_bound_before_applying_the_overlay() {
        let directory = tempfile::tempdir().expect("locale directory");
        let path = directory.path().join("locale.json");
        let mut exact = br#"{"smoke":"ok"}"#.to_vec();
        exact.resize(MAX_LOCALE_FILE_BYTES as usize, b' ');
        std::fs::write(&path, &exact).expect("write exact-limit locale");

        let mut loader = TranslationLoader::builtin();
        loader
            .apply_locale_file(Locale::English, &path)
            .expect("exact-limit locale file is accepted");
        assert_eq!(loader.get(Locale::English, "smoke").as_deref(), Some("ok"));

        exact.push(b' ');
        std::fs::write(&path, &exact).expect("write over-limit locale");
        let error = loader
            .apply_locale_file(Locale::English, &path)
            .expect_err("one byte above the file cap is rejected");
        assert!(format!("{error:#}").contains("262144"));
        assert_eq!(loader.get(Locale::English, "smoke").as_deref(), Some("ok"));
    }

    #[test]
    fn locale_reader_rejects_growth_after_metadata_at_cap_plus_one() {
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            cursor: Cursor::new(vec![b'x'; 5]),
            reads: Arc::clone(&reads),
        };
        let error = TranslationLoader::read_locale_file_bytes_from_reader(reader, 4, 4)
            .expect_err("grown locale file");
        assert!(error.to_string().contains("larger than 4"));
        assert_eq!(reads.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn locale_reader_rejects_initial_metadata_without_reading() {
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            cursor: Cursor::new(vec![b'x'; 5]),
            reads: Arc::clone(&reads),
        };
        let error = TranslationLoader::read_locale_file_bytes_from_reader(
            reader,
            MAX_LOCALE_FILE_BYTES + 1,
            MAX_LOCALE_FILE_BYTES,
        )
        .expect_err("initially oversized locale file");
        assert!(error.to_string().contains("limit is"));
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }
}
