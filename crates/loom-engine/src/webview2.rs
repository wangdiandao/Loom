//! Zero-extra-syscall Microsoft Edge WebView2 (`msedgewebview2.exe`) host
//! application attribution parser.
//!
//! Operates strictly on in-memory `ProcessColdMeta::command_line` strings already
//! cached by the slow lane — performs zero OS calls.

/// Returns `true` if `image_name` refers to the Edge WebView2 runtime (`msedgewebview2.exe`).
#[inline]
pub fn is_webview2_image(image_name: &str) -> bool {
    image_name.eq_ignore_ascii_case("msedgewebview2.exe")
}

/// Extracts the host executable filename from a `msedgewebview2.exe` process's cached
/// command line (`--webview-exe-name=<host.exe>`).
///
/// Returns `None` if `image_name` is not `msedgewebview2.exe`, if `command_line`
/// has not yet been resolved on the slow lane, or if `--webview-exe-name=` is absent.
pub fn extract_webview2_host_exe<'a>(
    image_name: &str,
    command_line: Option<&'a str>,
) -> Option<&'a str> {
    if !is_webview2_image(image_name) {
        return None;
    }
    let cmd = command_line?;
    extract_flag_value(cmd, "--webview-exe-name=").map(extract_basename)
}

/// Extracts the value immediately following a Chromium `--flag=` switch from a Windows
/// command line string, supporting both unquoted and double-quoted values.
fn extract_flag_value<'a>(cmd: &'a str, flag_prefix: &str) -> Option<&'a str> {
    let bytes = cmd.as_bytes();
    let prefix_bytes = flag_prefix.as_bytes();
    if bytes.len() < prefix_bytes.len() {
        return None;
    }

    let mut pos = 0;
    while pos + prefix_bytes.len() <= bytes.len() {
        let at_boundary =
            pos == 0 || bytes[pos - 1].is_ascii_whitespace() || bytes[pos - 1] == b'"';
        if at_boundary && bytes[pos..pos + prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes) {
            let val_start = pos + prefix_bytes.len();
            let rest = &cmd[val_start..];
            if let Some(after_quote) = rest.strip_prefix('"') {
                let end = after_quote.find('"').unwrap_or(after_quote.len());
                let val = after_quote[..end].trim();
                return (!val.is_empty()).then_some(val);
            }
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '"')
                .unwrap_or(rest.len());
            let val = rest[..end].trim();
            return (!val.is_empty()).then_some(val);
        }
        pos += 1;
    }
    None
}

/// Extracts the trailing executable filename if `raw` includes directory separators.
#[inline]
fn extract_basename(raw: &str) -> &str {
    raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_webview2_or_missing_cmdline_returns_none() {
        assert_eq!(
            extract_webview2_host_exe("chrome.exe", Some("--webview-exe-name=Teams.exe")),
            None
        );
        assert_eq!(extract_webview2_host_exe("msedgewebview2.exe", None), None);
        assert_eq!(
            extract_webview2_host_exe(
                "msedgewebview2.exe",
                Some("--type=utility --utility-sub-type=network.mojom.NetworkService"),
            ),
            None
        );
    }

    #[test]
    fn extracts_host_exe_names_across_command_line_formats() {
        assert_eq!(
            extract_webview2_host_exe(
                "MSEdgeWebView2.exe",
                Some(
                    r#""C:\Program Files\WebView2\msedgewebview2.exe" --embedded-browser-webview=1 --webview-exe-name=Teams.exe"#
                ),
            ),
            Some("Teams.exe")
        );
        assert_eq!(
            extract_webview2_host_exe(
                "msedgewebview2.exe",
                Some(
                    r#"msedgewebview2.exe --type=renderer --webview-exe-name="My Cool App.exe" --lang=en-US"#
                ),
            ),
            Some("My Cool App.exe")
        );
        assert_eq!(
            extract_webview2_host_exe(
                "msedgewebview2.exe",
                Some(
                    r#"msedgewebview2.exe --type=gpu-process --webview-exe-name=C:\Apps\Outlook.exe"#
                ),
            ),
            Some("Outlook.exe")
        );
        assert_eq!(
            extract_webview2_host_exe(
                "msedgewebview2.exe",
                Some("--type=crashpad-handler --webview-exe-name=Widgets.exe"),
            ),
            Some("Widgets.exe")
        );
    }
}
