//! Image downloads from Instagram's CDN with Windows' own HTTP stack (WinHTTP). CDN URLs are
//! signed and public, so no cookies are sent; only Instagram's image hosts are allowed. Also
//! taqueria's own update checks and downloads, from GitHub only.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use windows::{
    Win32::Networking::WinHttp::*,
    core::{HSTRING, PCWSTR, w},
};

/// Largest image we accept; feed photos are ~100–400 KB.
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Hosts images may come from (`scontent-*.cdninstagram.com`, `instagram.*.fna.fbcdn.net`, …).
pub fn allowed(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, p)).unwrap_or((rest, ""));
    // cdn.fbsbx.com: voice notes and GIF files.
    let ok = !host.contains([':', '@']) && (host.ends_with(".cdninstagram.com") || host.ends_with(".fbcdn.net") || host == "cdn.fbsbx.com");
    ok.then_some((host, path))
}

struct Session(*mut core::ffi::c_void);
// WinHTTP session handles may be shared across threads.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

fn session() -> Result<&'static Session, String> {
    static S: OnceLock<Session> = OnceLock::new();
    let s = S.get_or_init(|| Session(unsafe { WinHttpOpen(w!("Lumen"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0) }));
    if s.0.is_null() { Err("Не удалось инициализировать WinHTTP".into()) } else { Ok(s) }
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}
// WinHTTP handles are thread-safe; one connect handle per host is shared by the image workers.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

/// `TAQUERIA_CDN_NO_POOL=1`: a fresh connection per image (the old behaviour; kept for A/B timing).
fn pool_on() -> bool {
    std::env::var_os("TAQUERIA_CDN_NO_POOL").is_none()
}

/// One WinHTTP connect handle per CDN host, kept for the life of the process: the connection cache
/// on it reuses TLS connections between images instead of a handshake per photo.
fn connections() -> &'static Mutex<HashMap<String, Arc<Handle>>> {
    static CONNS: OnceLock<Mutex<HashMap<String, Arc<Handle>>>> = OnceLock::new();
    CONNS.get_or_init(Default::default)
}

fn connect(host: &str) -> Result<Arc<Handle>, String> {
    let s = session()?;
    if !pool_on() {
        let h = Handle(unsafe { WinHttpConnect(s.0, &HSTRING::from(host), 443, 0) });
        if h.0.is_null() {
            return Err(format!("Не удалось подключиться к {host}"));
        }
        return Ok(Arc::new(h));
    }
    let mut map = connections().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = map.get(host) {
        return Ok(h.clone());
    }
    let h = Handle(unsafe { WinHttpConnect(s.0, &HSTRING::from(host), 443, 0) });
    if h.0.is_null() {
        return Err(format!("Не удалось подключиться к {host}"));
    }
    let h = Arc::new(h);
    map.insert(host.to_owned(), h.clone());
    Ok(h)
}

fn forget(host: &str) {
    connections().lock().unwrap_or_else(|e| e.into_inner()).remove(host);
}

/// Blocking GET of an allowed CDN URL. Call from a worker thread.
pub fn get(url: &str) -> Result<Vec<u8>, String> {
    let (host, path) = allowed(url).ok_or_else(|| "Недопустимый адрес CDN Instagram".to_owned())?;
    // JPEG decodes everywhere; ask for it rather than HEIC/AVIF.
    fetch(host, path, "Accept: image/jpeg,image/webp;q=0.9,*/*;q=0.5\r\n", MAX_BYTES)
}

/// Blocking GET from GitHub (release info and downloads; WinHTTP follows GitHub's redirect to its
/// download host itself). Call from a worker thread.
pub fn get_github(url: &str, max: usize) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("Адрес должен начинаться с https")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !matches!(host, "api.github.com" | "github.com") {
        return Err(format!("{host} — это не GitHub"));
    }
    fetch(host, path, "Accept: application/vnd.github+json, application/octet-stream\r\n", max)
}

fn fetch(host: &str, path: &str, accept: &str, max: usize) -> Result<Vec<u8>, String> {
    let pooled = pool_on();
    match fetch_once(host, path, accept, max) {
        Ok(v) => Ok(v),
        // A pooled connection may have been closed while idle: drop it and retry once on a fresh one.
        Err(e) if pooled => {
            forget(host);
            fetch_once(host, path, accept, max).map_err(|_| e)
        }
        Err(e) => Err(e),
    }
}

fn fetch_once(host: &str, path: &str, accept: &str, max: usize) -> Result<Vec<u8>, String> {
    let conn = connect(host)?;
    let t0 = std::time::Instant::now();
    unsafe {
        let object = HSTRING::from(format!("/{path}"));
        let req = Handle(WinHttpOpenRequest(conn.0, w!("GET"), &object, PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE));
        if req.0.is_null() {
            return Err("Не удалось создать запрос".into());
        }
        let headers: Vec<u16> = accept.encode_utf16().collect();
        WinHttpSendRequest(req.0, Some(&headers), None, 0, 0, 0).map_err(|e| format!("ошибка отправки запроса: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|e| format!("ошибка получения ответа: {e}"))?;
        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut u32 as *mut _), &mut len, std::ptr::null_mut())
            .map_err(|e| format!("ошибка чтения статуса: {e}"))?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0u32;
            WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read).map_err(|e| format!("ошибка чтения ответа: {e}"))?;
            if read == 0 {
                eprintln!("[perf] cdn {host} {} KB in {:.0} ms (at {:.2}s)", out.len() / 1024, t0.elapsed().as_secs_f64() * 1000.0, crate::since_start());
                return Ok(out);
            }
            out.extend_from_slice(&buf[..read as usize]);
            if out.len() > max {
                return Err("Ответ слишком большой".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::allowed;

    #[test]
    fn only_instagram_image_hosts() {
        assert_eq!(allowed("https://scontent-ams2-1.cdninstagram.com/v/t51/x.jpg?a=1"), Some(("scontent-ams2-1.cdninstagram.com", "v/t51/x.jpg?a=1")));
        assert!(allowed("https://instagram.ftbs3-1.fna.fbcdn.net/v/a.jpg").is_some());
        for bad in [
            "http://scontent.cdninstagram.com/x.jpg",
            "https://evil.com/cdninstagram.com/x.jpg",
            "https://cdninstagram.com.evil.com/x",
            "https://user@scontent.cdninstagram.com/x",
            "https://scontent.cdninstagram.com:8443/x",
            "https://www.instagram.com/api/v1/",
        ] {
            assert!(allowed(bad).is_none(), "{bad}");
        }
    }
}
