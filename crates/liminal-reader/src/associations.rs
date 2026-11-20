//! Make the reader the opener for Markdown files, for the current user.
//!
//! `liminaldoc-reader --register-associations` and
//! `--unregister-associations` do what the WPF viewer's
//! `FileAssociationRegistrar` did, and the same on Linux desktops.
//!
//! - **Windows**: per-user keys under `HKCU\Software\Classes`: a ProgID that
//!   opens files with this executable, the `.md` and `.markdown` extensions
//!   pointed at it and listed under `OpenWithProgids`, and an
//!   `Applications\<exe>` entry so it appears in "Open with". Windows guards
//!   the default app itself, so it may still ask once to confirm ("Always
//!   use this app" in Open with, or Settings → Apps → Default apps).
//! - **Linux**: a `.desktop` entry in `~/.local/share/applications` that
//!   handles `text/markdown`, made the default with `xdg-mime`.
//! - **macOS**: file types belong to an app bundle's `Info.plist`, which a
//!   bare executable does not have; registration says so and does nothing.
//!
//! Nothing is written outside the user's own settings, and unregistering
//! removes only what registering wrote.

use std::path::{Path, PathBuf};

/// The extensions registered, with the leading dot.
pub const MARKDOWN_EXTENSIONS: [&str; 2] = [".md", ".markdown"];

/// What registering or unregistering did, in words for the person who ran it.
pub type Outcome = Result<String, String>;

/// Register the running executable as the Markdown opener.
pub fn register() -> Outcome {
    let executable = current_executable()?;
    platform::register(&executable)
}

/// Remove what [`register`] wrote.
pub fn unregister() -> Outcome {
    let executable = current_executable()?;
    platform::unregister(&executable)
}

fn current_executable() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(|path| path.canonicalize().or(Ok(path)))
        .map(strip_verbatim_prefix)
        .map_err(|error| format!("could not find this program's own path: {error}"))
}

/// `canonicalize` on Windows returns `\\?\C:\...`, which the shell accepts in
/// a command line but shows in Open with as an unfamiliar path.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

/// The command a shell runs to open `%1` with `executable`.
pub fn open_command(executable: &Path) -> String {
    format!("\"{}\" \"%1\"", executable.display())
}

#[cfg(target_os = "windows")]
mod platform {
    #![allow(unsafe_code)]

    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    use super::{MARKDOWN_EXTENSIONS, Outcome, open_command};

    const PROG_ID: &str = "Liminaldoc.Markdown";
    const CLASSES: &str = r"Software\Classes";

    pub fn register(executable: &Path) -> Outcome {
        let command = open_command(executable);
        let application = application_id(executable);

        let app_key = format!(r"{CLASSES}\Applications\{application}");
        set_default(&app_key, "Liminaldoc Reader")?;
        set_default(&format!(r"{app_key}\shell\open\command"), &command)?;
        for extension in MARKDOWN_EXTENSIONS {
            set_value(&format!(r"{app_key}\SupportedTypes"), extension, "")?;
        }

        let prog_key = format!(r"{CLASSES}\{PROG_ID}");
        set_default(&prog_key, "Markdown Document")?;
        set_default(
            &format!(r"{prog_key}\DefaultIcon"),
            &format!("\"{}\",0", executable.display()),
        )?;
        set_default(&format!(r"{prog_key}\shell\open\command"), &command)?;

        for extension in MARKDOWN_EXTENSIONS {
            let extension_key = format!(r"{CLASSES}\{extension}");
            set_default(&extension_key, PROG_ID)?;
            set_value(&format!(r"{extension_key}\OpenWithProgids"), PROG_ID, "")?;
        }
        notify_shell();
        Ok(format!(
            "Registered {} for {} files for this user.\n\
             If Windows still opens them with another app, choose Liminaldoc Reader once \
             under Open with → Always, or in Settings → Apps → Default apps.",
            executable.display(),
            MARKDOWN_EXTENSIONS.join(" and "),
        ))
    }

    pub fn unregister(executable: &Path) -> Outcome {
        for extension in MARKDOWN_EXTENSIONS {
            let extension_key = format!(r"{CLASSES}\{extension}");
            // The extension's default is ours only if it still names our
            // ProgID; another app may have claimed it since.
            if get_default(&extension_key).as_deref() == Some(PROG_ID) {
                delete_value(&extension_key, "")?;
            }
            delete_value(&format!(r"{extension_key}\OpenWithProgids"), PROG_ID)?;
        }
        delete_tree(&format!(
            r"{CLASSES}\Applications\{}",
            application_id(executable)
        ))?;
        delete_tree(&format!(r"{CLASSES}\{PROG_ID}"))?;
        notify_shell();
        Ok(format!(
            "Removed Liminaldoc Reader's {} registration for this user.",
            MARKDOWN_EXTENSIONS.join(" and ")
        ))
    }

    fn application_id(executable: &Path) -> String {
        executable.file_name().map_or_else(
            || "liminaldoc-reader.exe".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An open registry key, closed when dropped.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful RegCreateKeyExW or
            // RegOpenKeyExW and is closed exactly once, here.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn create(path: &str) -> Result<Key, String> {
        let path_w = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `path_w` is NUL-terminated and outlives the call; `key` is
        // a valid out-pointer; the optional pointers are null as allowed.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path_w.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE | KEY_READ,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(Key(key))
        } else {
            Err(format!(r"could not create HKCU\{path} (error {status})"))
        }
    }

    fn open(path: &str) -> Option<Key> {
        let path_w = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: as in `create`.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                path_w.as_ptr(),
                0,
                KEY_READ | KEY_WRITE,
                &mut key,
            )
        };
        (status == ERROR_SUCCESS).then_some(Key(key))
    }

    fn set_value(path: &str, name: &str, value: &str) -> Result<(), String> {
        let key = create(path)?;
        let name_w = wide(name);
        let value_w = wide(value);
        let bytes = u32::try_from(value_w.len() * 2).map_err(|_| "value too long".to_owned())?;
        // SAFETY: the key is open for writing; name and data are
        // NUL-terminated UTF-16 buffers whose byte length is passed.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                if name.is_empty() {
                    std::ptr::null()
                } else {
                    name_w.as_ptr()
                },
                0,
                REG_SZ,
                value_w.as_ptr().cast(),
                bytes,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!(r"could not write HKCU\{path} (error {status})"))
        }
    }

    fn set_default(path: &str, value: &str) -> Result<(), String> {
        set_value(path, "", value)
    }

    fn get_default(path: &str) -> Option<String> {
        let key = open(path)?;
        let mut buffer = vec![0u16; 512];
        let mut bytes = (buffer.len() * 2) as u32;
        let mut kind = 0u32;
        // SAFETY: the buffer and its byte length are passed together; the
        // default value is named by a null pointer.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                std::ptr::null(),
                std::ptr::null(),
                &mut kind,
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS || kind != REG_SZ {
            return None;
        }
        buffer.truncate(bytes as usize / 2);
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        Some(String::from_utf16_lossy(&buffer))
    }

    fn delete_value(path: &str, name: &str) -> Result<(), String> {
        let Some(key) = open(path) else {
            return Ok(());
        };
        let name_w = wide(name);
        // SAFETY: the key is open; the name is NUL-terminated or null for
        // the default value.
        let status = unsafe {
            RegDeleteValueW(
                key.0,
                if name.is_empty() {
                    std::ptr::null()
                } else {
                    name_w.as_ptr()
                },
            )
        };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!(
                r"could not delete a value of HKCU\{path} (error {status})"
            ))
        }
    }

    fn delete_tree(path: &str) -> Result<(), String> {
        let path_w = wide(path);
        // SAFETY: the path is NUL-terminated and names a subkey of HKCU.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path_w.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!(r"could not delete HKCU\{path} (error {status})"))
        }
    }

    fn notify_shell() {
        // SAFETY: SHCNE_ASSOCCHANGED takes no items; both are null.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::Outcome;

    const DESKTOP_FILE: &str = "liminaldoc-reader.desktop";
    const MIME_TYPES: [&str; 2] = ["text/markdown", "text/x-markdown"];

    fn applications_dir() -> Result<PathBuf, String> {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|data| data.join("applications"))
            .ok_or_else(|| "neither XDG_DATA_HOME nor HOME is set".to_owned())
    }

    /// Quote an argument for a desktop entry's `Exec` key.
    fn exec_quote(path: &Path) -> String {
        let mut quoted = String::from("\"");
        for character in path.to_string_lossy().chars() {
            if matches!(character, '"' | '`' | '$' | '\\') {
                quoted.push('\\');
            }
            quoted.push(character);
        }
        quoted.push('"');
        quoted
    }

    pub fn desktop_entry(executable: &Path) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Liminaldoc Reader\n\
             Comment=Read Markdown and PDF documents\n\
             Exec={} %f\n\
             MimeType={};\n\
             Terminal=false\n\
             Categories=Office;Viewer;\n",
            exec_quote(executable),
            MIME_TYPES.join(";"),
        )
    }

    /// Run a desktop helper if it is installed; its absence is not an error.
    fn run_helper(program: &str, arguments: &[&str]) -> Option<bool> {
        Command::new(program)
            .args(arguments)
            .status()
            .ok()
            .map(|status| status.success())
    }

    pub fn register(executable: &Path) -> Outcome {
        let directory = applications_dir()?;
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        let entry = directory.join(DESKTOP_FILE);
        std::fs::write(&entry, desktop_entry(executable))
            .map_err(|error| format!("could not write {}: {error}", entry.display()))?;
        let directory_text = directory.to_string_lossy().into_owned();
        run_helper("update-desktop-database", &[directory_text.as_str()]);
        let mut arguments = vec!["default", DESKTOP_FILE];
        arguments.extend(MIME_TYPES);
        let defaulted = run_helper("xdg-mime", &arguments);
        Ok(match defaulted {
            Some(true) => format!(
                "Registered {} as the opener for Markdown files ({}).",
                executable.display(),
                entry.display()
            ),
            _ => format!(
                "Wrote {}, but xdg-mime could not make it the default; choose \
                 Liminaldoc Reader in your file manager's Open With.",
                entry.display()
            ),
        })
    }

    pub fn unregister(_executable: &Path) -> Outcome {
        let directory = applications_dir()?;
        let entry = directory.join(DESKTOP_FILE);
        match std::fs::remove_file(&entry) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove {}: {error}", entry.display())),
        }
        let directory_text = directory.to_string_lossy().into_owned();
        run_helper("update-desktop-database", &[directory_text.as_str()]);
        Ok(format!(
            "Removed {}. Markdown files fall back to the next application that handles them.",
            entry.display()
        ))
    }
}

#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
mod platform {
    use std::path::Path;

    use super::Outcome;

    pub fn register(_executable: &Path) -> Outcome {
        Err(
            "on this system, file types are registered by an application bundle; \
             choose Liminaldoc Reader with Open With instead"
                .to_owned(),
        )
    }

    pub fn unregister(_executable: &Path) -> Outcome {
        Ok("nothing was registered on this system".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_command_quotes_the_program_and_the_file() {
        assert_eq!(
            open_command(Path::new(
                r"C:\Program Files\Liminaldoc\liminaldoc-reader.exe"
            )),
            r#""C:\Program Files\Liminaldoc\liminaldoc-reader.exe" "%1""#
        );
    }

    #[test]
    fn verbatim_prefixes_are_dropped_but_unc_paths_kept() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\bin\reader.exe")),
            PathBuf::from(r"C:\bin\reader.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\reader.exe")),
            PathBuf::from(r"\\?\UNC\server\share\reader.exe")
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_desktop_entry_escapes_the_program_path() {
        let entry = platform::desktop_entry(Path::new("/opt/my $app/reader"));
        assert!(entry.contains("Exec=\"/opt/my \\$app/reader\" %f"));
        assert!(entry.contains("MimeType=text/markdown;text/x-markdown;"));
    }
}
