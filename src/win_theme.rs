//! Windows 主题、强调色与注册表原生读取（使用 `advapi32::RegGetValueW` 进程内直接读取，零 `reg.exe` 子进程开销）。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn key(self) -> &'static str {
        match self {
            ThemeMode::Auto => "auto",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    pub fn from_key(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "light" | "浅色" => ThemeMode::Light,
            "dark" | "深色" => ThemeMode::Dark,
            _ => ThemeMode::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Auto => "跟随系统",
            ThemeMode::Light => "浅色",
            ThemeMode::Dark => "深色",
        }
    }
}

/// 系统外观。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SystemAppearance {
    /// 是否深色模式（未取到注册表时按浅色处理）。
    pub dark: bool,
    /// 系统强调色（RGB）。
    pub accent: Option<(u8, u8, u8)>,
}

/// 解析 `reg query` 输出中的某个值（保留用于文本格式兼容测试）。
pub fn parse_reg_value(output: &str, value: &str) -> Option<String> {
    for line in output.lines() {
        let line = line.trim();
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        if name != value {
            continue;
        }
        let _kind = parts.next();
        let rest: Vec<&str> = parts.collect();
        if rest.is_empty() {
            return None;
        }
        return Some(rest.join(" ").trim().to_string());
    }
    None
}

/// 解析 DWORD 文本（支持 0x 前缀）。
pub fn parse_dword(text: &str) -> Option<u32> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u32>().ok()
    }
}

/// Windows 的 `AccentColor` 是 32 位颜色，按 ABGR 解析。
pub fn abgr_to_rgb(value: u32) -> (u8, u8, u8) {
    let r = (value & 0xFF) as u8;
    let g = ((value >> 8) & 0xFF) as u8;
    let b = ((value >> 16) & 0xFF) as u8;
    (r, g, b)
}

/// ARGB（`ColorizationColor`）→ RGB。
pub fn argb_to_rgb(value: u32) -> (u8, u8, u8) {
    let r = ((value >> 16) & 0xFF) as u8;
    let g = ((value >> 8) & 0xFF) as u8;
    let b = (value & 0xFF) as u8;
    (r, g, b)
}

#[cfg(windows)]
pub mod win_reg {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const HKEY_CURRENT_USER: isize = -2147483647i32 as isize; // 0x80000001
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut u8,
            pcb_data: *mut u32,
        ) -> i32;
    }

    fn to_wide_null(text: &str) -> Vec<u16> {
        OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// 进程内直接读取 `HKCU` 下的 `REG_DWORD`，微秒级耗时且不创建任何子进程。
    pub fn read_hkcu_dword(sub_key: &str, value_name: &str) -> Option<u32> {
        let sub = to_wide_null(sub_key);
        let val = to_wide_null(value_name);
        let mut data: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut data as *mut u32).cast::<u8>(),
                &mut size,
            )
        };
        if status == 0 {
            Some(data)
        } else {
            None
        }
    }

    /// 进程内直接读取 `HKCU` 下的 `REG_SZ`（原生 UTF-16 解码，无代码页乱码问题）。
    pub fn read_hkcu_string(sub_key: &str, value_name: &str) -> Option<String> {
        let sub = to_wide_null(sub_key);
        let val = to_wide_null(value_name);
        let mut size: u32 = 0;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status != 0 || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut actual = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual,
            )
        };
        if status != 0 {
            return None;
        }
        let word_len = (actual as usize / 2).min(buf.len());
        let slice = &buf[..word_len];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(
            OsString::from_wide(&slice[..end])
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[cfg(not(windows))]
pub mod win_reg {
    pub fn read_hkcu_dword(_sub_key: &str, _value_name: &str) -> Option<u32> {
        None
    }

    pub fn read_hkcu_string(_sub_key: &str, _value_name: &str) -> Option<String> {
        None
    }
}

/// 读取系统外观；失败时回落到浅色 + 默认强调色。
pub fn detect() -> SystemAppearance {
    let dark = win_reg::read_hkcu_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    )
    .map(|value| value == 0)
    .unwrap_or(false);

    let accent = win_reg::read_hkcu_dword(r"Software\Microsoft\Windows\DWM", "AccentColor")
        .map(abgr_to_rgb)
        .or_else(|| {
            win_reg::read_hkcu_dword(r"Software\Microsoft\Windows\DWM", "ColorizationColor")
                .map(argb_to_rgb)
        })
        // 全黑/全白通常表示未启用主题色，忽略
        .filter(|&(r, g, b)| !(r < 8 && g < 8 && b < 8 || r > 247 && g > 247 && b > 247));

    SystemAppearance { dark, accent }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_registry_output() {
        let sample = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\r\n    AppsUseLightTheme    REG_DWORD    0x0\r\n\r\n";
        assert_eq!(
            parse_reg_value(sample, "AppsUseLightTheme").as_deref(),
            Some("0x0")
        );
        assert_eq!(parse_dword("0x0"), Some(0));
        assert_eq!(parse_dword("1"), Some(1));
        assert_eq!(parse_dword("0x1a"), Some(26));
        assert_eq!(parse_reg_value(sample, "Missing"), None);
    }

    #[test]
    fn parses_colors() {
        assert_eq!(abgr_to_rgb(0x006B_8516), (0x16, 0x85, 0x6b));
        assert_eq!(argb_to_rgb(0xFF16_856B), (0x16, 0x85, 0x6b));
    }

    #[test]
    fn theme_mode_roundtrip() {
        for mode in [ThemeMode::Auto, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::from_key(mode.key()), mode);
        }
        assert_eq!(ThemeMode::from_key("深色"), ThemeMode::Dark);
    }

    #[test]
    fn native_detect_does_not_panic() {
        let _ = detect();
    }
}
