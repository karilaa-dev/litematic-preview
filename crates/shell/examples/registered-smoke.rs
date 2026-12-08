//! Exercise per-user registrations through Windows Shell and the COM surrogate.
//! Run after install.ps1 with a fresh, locally generated small.litematic.
#[cfg(not(windows))]
fn main() {
    eprintln!("The registered Shell smoke harness requires Windows x64.");
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    registered::run()
}

#[cfg(windows)]
mod registered {
    use std::{
        collections::HashSet,
        ffi::OsString,
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        time::{Duration, Instant},
    };
    use windows::{
        core::{w, Interface, Owned, GUID, HSTRING, PCWSTR, PWSTR},
        Win32::{
            Foundation::{HANDLE, HWND, LPARAM, RECT, SIZE, WPARAM},
            Graphics::Gdi::*,
            Security::{
                GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
                GetTokenInformation, IsValidSid, TokenIntegrityLevel,
                SECURITY_MANDATORY_LABEL_AUTHORITY, SECURITY_MAX_SID_SIZE, TOKEN_MANDATORY_LABEL,
                TOKEN_QUERY,
            },
            System::{
                Com::*,
                Ole::IOleWindow,
                Threading::{
                    GetCurrentProcessId, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
                    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                },
            },
            UI::{
                Shell::{PropertiesSystem::IInitializeWithStream, *},
                WindowsAndMessaging::*,
            },
        },
    };

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
    const PREVIEW: GUID = GUID::from_u128(0x42f71b69_0d5e_48de_95a4_35eaf6068402);

    pub fn run() -> Result<()> {
        let fixture = std::env::args_os()
            .nth(1)
            .ok_or("usage: registered-smoke <fixture.litematic|.schem>")?;
        let path = std::path::absolute(fixture)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| HSTRING::from(format!(".{e}")))
            .ok_or("fixture must have a file extension")?;
        let wide = HSTRING::from(path.as_os_str());
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            // COM pointers created by exercise() are released before teardown.
            let result = exercise(&wide, &ext);
            CoUninitialize();
            result
        }
    }

    unsafe fn exercise(path: &HSTRING, ext: &HSTRING) -> Result<()> {
        eprintln!("Requesting a thumbnail through IShellItemImageFactory");
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(path, None)?;
        let bmp = factory.GetImage(SIZE { cx: 192, cy: 192 }, SIIGBF_THUMBNAILONLY)?;
        let result = inspect_bitmap(bmp);
        let _ = DeleteObject(bmp.into());
        result?;

        eprintln!("Resolving the registered preview handler");
        let mut class = [0u16; 64];
        let mut capacity = class.len() as u32;
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_SHELLEXTENSION,
            ext,
            w!("{8895b1c6-b41f-4c1c-a562-0d564250836f}"),
            Some(PWSTR(class.as_mut_ptr())),
            &mut capacity,
        )
        .ok()?;
        let clsid = CLSIDFromString(PCWSTR(class.as_ptr()))?;
        if clsid != PREVIEW {
            return Err(format!("unexpected registered preview class {clsid:?}").into());
        }

        eprintln!("Activating the registered CLSID with CLSCTX_LOCAL_SERVER");
        let preview: IPreviewHandler = CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER)?;
        let source: IInitializeWithStream = preview.cast()?;
        let stream =
            SHCreateStreamOnFileEx(path, (STGM_READ | STGM_SHARE_DENY_NONE).0, 0, false, None)?;
        source.Initialize(&stream, STGM_READ.0)?;
        let host = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("Registered preview smoke"),
            WS_POPUP,
            0,
            0,
            500,
            500,
            None,
            None,
            None,
            None,
        )?;
        let result = exercise_pane(&preview, host);
        let unloaded = preview.Unload();
        let destroyed = DestroyWindow(host);
        result?;
        unloaded?;
        destroyed?;
        println!("Registered preview lifecycle passed");
        Ok(())
    }

    unsafe fn inspect_bitmap(bmp: HBITMAP) -> Result<()> {
        let mut bitmap = BITMAP::default();
        if GetObjectW(
            bmp.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut bitmap).cast()),
        ) == 0
        {
            return Err("GetObjectW did not return a bitmap".into());
        }
        let (w, h) = (bitmap.bmWidth, bitmap.bmHeight);
        if !(32..=192).contains(&w) || !(32..=192).contains(&h) {
            return Err(format!("unexpected Shell thumbnail dimensions {w}x{h}").into());
        }
        // The Shell can resize or copy the provider DIB into another HBITMAP.
        // Ask GDI for BGRA instead of assuming bmBits is directly accessible.
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        let rows = GetDIBits(
            dc,
            bmp,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        if rows != h {
            return Err(format!("GDI returned {rows} of {h} rows").into());
        }
        let colors: HashSet<_> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] != p[1] || p[1] != p[2])
            .map(|p| [p[0], p[1], p[2]])
            .collect();
        if colors.len() < 4 {
            return Err("Shell thumbnail lacks the fixture's colored faces".into());
        }
        println!(
            "Shell returned a {w}x{h} thumbnail with {} distinct non-gray colors",
            colors.len()
        );
        Ok(())
    }

    unsafe fn integrity_rid(process: HANDLE) -> Result<u32> {
        let mut handle = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut handle)?;
        let token = Owned::new(handle);
        // TokenIntegrityLevel fills a pointer-aligned label followed by the SID.
        const LEN: usize = size_of::<TOKEN_MANDATORY_LABEL>() + SECURITY_MAX_SID_SIZE as usize;
        let mut buffer = [0usize; LEN.div_ceil(size_of::<usize>())];
        let mut returned = 0;
        GetTokenInformation(
            *token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut returned,
        )?;
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = label.Label.Sid;
        if !IsValidSid(sid).as_bool()
            || *GetSidIdentifierAuthority(sid) != SECURITY_MANDATORY_LABEL_AUTHORITY
            || *GetSidSubAuthorityCount(sid) != 1
        {
            return Err("unexpected mandatory label SID".into());
        }
        Ok(*GetSidSubAuthority(sid, 0))
    }

    unsafe fn exercise_pane(preview: &IPreviewHandler, host: HWND) -> Result<()> {
        let mut rect = RECT {
            left: 3,
            top: 4,
            right: 429,
            bottom: 398,
        };
        preview.SetWindow(host, &rect)?;
        preview.DoPreview()?;
        rect.right -= 32;
        preview.SetRect(&rect)?;
        let child = preview.cast::<IOleWindow>()?.GetWindow()?;
        if !IsChild(host, child).as_bool() {
            return Err("preview HWND is outside supplied host".into());
        }
        let mut actual = RECT::default();
        GetClientRect(child, &mut actual)?;
        if actual.right != rect.right - rect.left || actual.bottom != rect.bottom - rect.top {
            return Err(format!("preview HWND size does not match SetRect: {actual:?}").into());
        }

        let mut pid = 0;
        GetWindowThreadProcessId(child, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return Err("expected an out-of-process preview HWND".into());
        }
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut name = vec![0u16; 32768];
        let mut n = name.len() as u32;
        QueryFullProcessImageNameW(
            *process,
            PROCESS_NAME_WIN32,
            PWSTR(name.as_mut_ptr()),
            &mut n,
        )?;
        let executable = PathBuf::from(OsString::from_wide(&name[..n as usize]));
        let basename = executable
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if !basename.eq_ignore_ascii_case("prevhost.exe") {
            return Err(format!("unexpected preview host {}", executable.display()).into());
        }
        println!(
            "Preview HWND belongs to {} (PID {pid})",
            executable.display()
        );
        match integrity_rid(*process) {
            Ok(rid) => println!("Prevhost process-token integrity RID 0x{rid:04x} (low = 0x1000)"),
            Err(e) => println!("Prevhost integrity level unavailable: {e}"),
        }
        // The remote host owns its message loop; also pump this STA's host
        // messages while waiting for the detailed worker result.
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let mut title = [0u16; 128];
            let mut written = 0;
            // WM_GETTEXT is a system message that User32 marshals across processes.
            let result = SendMessageTimeoutW(
                child,
                WM_GETTEXT,
                WPARAM(title.len()),
                LPARAM(title.as_mut_ptr() as isize),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                1000,
                Some(&mut written),
            );
            if result.0 == 0 || written >= title.len() {
                return Err("could not read remote preview status".into());
            }
            match String::from_utf16_lossy(&title[..written]).as_str() {
                "Interactive schematic preview" => return Ok(()),
                "Preview unavailable" => return Err("surrogate failed to render preview".into()),
                _ if Instant::now() >= deadline => {
                    return Err("timed out waiting for interactive preview".into())
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}
