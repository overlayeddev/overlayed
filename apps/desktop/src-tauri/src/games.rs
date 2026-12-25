use serde::{Deserialize, Serialize};
use std::{
  path::PathBuf,
  sync::{Condvar, Mutex},
};
#[cfg(windows)]
use tauri::AppHandle;
use tauri::{Manager, State};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Filter {
  enabled: bool,
  games: Vec<String>,
}

impl Filter {
  #[cfg(any(windows, test))]
  fn allows(&self, active: Option<&str>) -> bool {
    !self.enabled
      || active.is_some_and(|name| {
        self
          .games
          .iter()
          .any(|game| game.to_lowercase() == name.to_lowercase())
      })
  }
}

#[cfg(any(windows, test))]
enum Foreground<'a> {
  Hud,
  App(&'a str),
  Other,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct Visibility {
  last_game: Option<String>,
}

#[cfg(any(windows, test))]
impl Visibility {
  fn update(&mut self, filter: &Filter, foreground: Foreground<'_>) -> bool {
    if !filter.enabled {
      self.last_game = None;
      return true;
    }

    let active = match foreground {
      Foreground::Hud => self.last_game.as_deref(),
      Foreground::App(name) => Some(name),
      Foreground::Other => None,
    };
    if !filter.allows(active) {
      self.last_game = None;
      return false;
    }
    if let Foreground::App(name) = foreground {
      if self.last_game.as_deref() != Some(name) {
        self.last_game = Some(name.to_owned());
      }
    }
    true
  }
}

pub struct Controller {
  file: PathBuf,
  current: Mutex<Filter>,
  changed: Condvar,
}

#[tauri::command]
pub fn game_filter(state: State<Controller>) -> Filter {
  state.current.lock().unwrap().clone()
}

#[tauri::command]
pub fn save_game_filter(state: State<Controller>, filter: Filter) -> Result<(), String> {
  if !cfg!(windows) {
    return Err("Foreground game filtering is supported on Windows only.".into());
  }
  let mut current = state.current.lock().unwrap();
  let bytes = serde_json::to_vec(&filter).map_err(|e| e.to_string())?;
  if let Some(dir) = state.file.parent() {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
  }
  let tmp = state.file.with_extension("tmp");
  std::fs::write(&tmp, bytes)
    .and_then(|_| std::fs::rename(tmp, &state.file))
    .map_err(|e| e.to_string())?;
  *current = filter;
  state.changed.notify_one();
  Ok(())
}

#[tauri::command]
pub fn running_games() -> Vec<String> {
  #[cfg(windows)]
  return native::windows();
  #[cfg(not(windows))]
  Vec::new()
}

#[cfg(windows)]
pub fn enabled(app: &AppHandle) -> bool {
  app.state::<Controller>().current.lock().unwrap().enabled
}

#[cfg(any(windows, test))]
fn load_filter(read: std::io::Result<Vec<u8>>, warn: impl FnOnce(&str)) -> Filter {
  match read {
    Ok(bytes) => match serde_json::from_slice(&bytes) {
      Ok(filter) => return filter,
      Err(error) => warn(&format!(
        "Could not parse foreground game settings ({:?})",
        error.classify()
      )),
    },
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
    Err(error) => warn(&format!(
      "Could not read foreground game settings ({:?})",
      error.kind()
    )),
  }
  Filter::default()
}

#[cfg(windows)]
pub fn start(window: &tauri::WebviewWindow) -> anyhow::Result<()> {
  let dir = window.app_handle().path().app_config_dir()?;

  let file = dir.join("foreground-games.json");
  let filter = load_filter(std::fs::read(&file), |warning| log::warn!("{warning}"));
  window.app_handle().manage(Controller {
    file,
    current: Mutex::new(filter),
    changed: Condvar::new(),
  });
  start_worker(window)?;
  Ok(())
}

#[cfg(not(windows))]
pub fn start(window: &tauri::WebviewWindow) -> anyhow::Result<()> {
  // Keep non-Windows platforms independent of the Windows filter.
  window.app_handle().manage(Controller {
    file: PathBuf::new(),
    current: Mutex::new(Filter::default()),
    changed: Condvar::new(),
  });
  Ok(())
}

#[cfg(windows)]
fn start_worker(window: &tauri::WebviewWindow) -> anyhow::Result<()> {
  let app = window.app_handle().clone();
  let hwnd = window.hwnd()?.0 as isize;
  std::thread::spawn(move || {
    let state = app.state::<Controller>();
    let mut filter = state.current.lock().unwrap();
    let mut lookup = native::ForegroundLookup::default();
    let mut visibility = Visibility::default();
    loop {
      if !filter.enabled {
        lookup.clear();
        native::set_visible(hwnd, visibility.update(&filter, Foreground::Other));
        // No timer or foreground queries in manual mode.
        filter = state.changed.wait_while(filter, |f| !f.enabled).unwrap();
        continue;
      }
      let active = if filter.games.is_empty() {
        lookup.clear();
        Foreground::Other
      } else {
        lookup.foreground(hwnd)
      };
      native::set_visible(hwnd, visibility.update(&filter, active));
      filter = state
        .changed
        .wait_timeout(filter, std::time::Duration::from_millis(250))
        .unwrap()
        .0;
    }
  });
  Ok(())
}

#[cfg(windows)]
mod native {
  use super::Foreground;
  use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{Duration, Instant},
  };
  use windows_sys::Win32::{
    Foundation::{CloseHandle, BOOL, HWND, INVALID_HANDLE_VALUE, LPARAM, WAIT_TIMEOUT},
    System::Diagnostics::ToolHelp::{
      CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
      TH32CS_SNAPPROCESS,
    },
    System::Threading::{
      OpenProcess, OpenThread, QueryFullProcessImageNameW, WaitForSingleObject,
      PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, THREAD_SYNCHRONIZE,
    },
    UI::WindowsAndMessaging::*,
  };

  // Read only public process-list metadata. This works even when a game
  // does not allow its executable path to be queried. No module or memory access.
  fn snapshot_name(pid: u32) -> Option<String> {
    unsafe {
      let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
      if snapshot == INVALID_HANDLE_VALUE {
        return None;
      }
      let mut entry: PROCESSENTRY32W = std::mem::zeroed();
      entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
      let mut available = Process32FirstW(snapshot, &mut entry);
      let mut result = None;
      while available != 0 {
        if entry.th32ProcessID == pid {
          let len = entry
            .szExeFile
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(entry.szExeFile.len());
          if len != 0 {
            result = String::from_utf16(&entry.szExeFile[..len]).ok();
          }
          break;
        }
        available = Process32NextW(snapshot, &mut entry);
      }
      CloseHandle(snapshot);
      result
    }
  }

  fn image_name(pid: u32) -> Option<String> {
    let mut path = [0u16; 32768];
    let mut len = path.len() as u32;
    unsafe {
      let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
      if handle == 0 {
        return None;
      }
      let ok = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len);
      CloseHandle(handle);
      if ok == 0 {
        return None;
      }
    }
    let full = String::from_utf16(&path[..len as usize]).ok()?;
    Some(full.rsplit('\\').next()?.to_owned())
  }

  #[derive(Clone, Copy, PartialEq, Eq)]
  struct WindowOwner {
    hwnd: HWND,
    pid: u32,
    tid: u32,
  }

  impl WindowOwner {
    fn get(hwnd: HWND) -> Option<Self> {
      if hwnd == 0 {
        return None;
      }
      let mut pid = 0;
      let tid = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
      (tid != 0 && pid != 0).then_some(Self { hwnd, pid, tid })
    }
  }

  fn process_name(pid: u32) -> Option<String> {
    image_name(pid).or_else(|| snapshot_name(pid))
  }

  fn executable(hwnd: HWND) -> Option<String> {
    let owner = WindowOwner::get(hwnd)?;
    if owner.pid == std::process::id() {
      return None;
    }
    let name = process_name(owner.pid)?;
    (WindowOwner::get(hwnd) == Some(owner)).then_some(name)
  }

  const RETRY_DELAY: Duration = Duration::from_secs(2);

  struct CachedWindow {
    owner: WindowOwner,
    lifetime: Option<OwnedHandle>,
    name: Option<String>,
    checked: Instant,
  }

  impl CachedWindow {
    fn owner_is_alive(&self) -> bool {
      self.lifetime.as_ref().is_some_and(|thread| unsafe {
        WaitForSingleObject(thread.as_raw_handle() as isize, 0) == WAIT_TIMEOUT
      })
    }

    fn is_current(&self, owner: WindowOwner, now: Instant) -> bool {
      self.owner == owner
        && (self.lifetime.is_none() || self.owner_is_alive())
        && (self.name.is_some() || now.duration_since(self.checked) < RETRY_DELAY)
    }
  }

  #[derive(Default)]
  pub struct ForegroundLookup {
    cached: Option<CachedWindow>,
  }

  impl ForegroundLookup {
    pub fn clear(&mut self) {
      self.cached = None;
    }

    fn resolve(
      &mut self,
      owner: WindowOwner,
      now: Instant,
      lookup: impl FnOnce(u32) -> Option<String>,
    ) {
      if self
        .cached
        .as_ref()
        .is_some_and(|entry| entry.is_current(owner, now))
      {
        return;
      }

      // Keep a handle that signals on exit so reused window and process IDs
      // cannot carry a cached executable name forward. Synchronization is enough.
      let mut handle = unsafe { OpenThread(THREAD_SYNCHRONIZE, 0, owner.tid) };
      if handle == 0 {
        handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, owner.pid) };
      }
      let lifetime = (handle != 0).then(|| unsafe { OwnedHandle::from_raw_handle(handle as _) });
      let mut entry = CachedWindow {
        owner,
        lifetime,
        name: None,
        checked: now,
      };
      if entry.owner_is_alive() {
        entry.name = lookup(owner.pid);
      }
      self.cached = Some(entry);
    }

    pub fn foreground(&mut self, hud: HWND) -> Foreground<'_> {
      let hwnd = unsafe { GetForegroundWindow() };
      let Some(owner) = WindowOwner::get(hwnd) else {
        self.clear();
        return Foreground::Other;
      };
      if owner.pid == std::process::id() {
        // Retain the backing game only while its window and owner still exist.
        if hwnd == hud
          && self.cached.as_ref().is_some_and(|entry| {
            entry.name.is_some()
              && entry.owner_is_alive()
              && WindowOwner::get(entry.owner.hwnd) == Some(entry.owner)
              && unsafe {
                IsWindowVisible(entry.owner.hwnd) != 0 && IsIconic(entry.owner.hwnd) == 0
              }
          })
        {
          return Foreground::Hud;
        }
        self.clear();
        return Foreground::Other;
      }

      self.resolve(owner, Instant::now(), process_name);
      if hwnd != unsafe { GetForegroundWindow() } || WindowOwner::get(hwnd) != Some(owner) {
        self.clear();
        return Foreground::Other;
      }
      self
        .cached
        .as_ref()
        .filter(|entry| entry.owner_is_alive())
        .and_then(|entry| entry.name.as_deref())
        .map_or(Foreground::Other, Foreground::App)
    }
  }

  #[cfg(test)]
  mod tests {
    use super::*;

    fn test_owner() -> WindowOwner {
      WindowOwner {
        hwnd: 1,
        pid: std::process::id(),
        tid: unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() },
      }
    }

    #[test]
    fn stable_foreground_reuses_fallback_but_window_changes_invalidate_it() {
      let mut cache = ForegroundLookup::default();
      let owner = test_owner();
      let now = Instant::now();
      let snapshots = std::cell::Cell::new(0);
      let fallback = |_| {
        snapshots.set(snapshots.get() + 1);
        snapshot_name(owner.pid)
      };

      for tick in 0..20 {
        cache.resolve(owner, now + Duration::from_millis(tick * 250), fallback);
        assert!(cache.cached.as_ref().unwrap().name.is_some());
      }

      assert_eq!(snapshots.get(), 1);

      let other_window = WindowOwner { hwnd: 2, ..owner };
      cache.resolve(other_window, now + Duration::from_secs(5), fallback);
      cache.clear();
      cache.resolve(owner, now + Duration::from_secs(6), fallback);
      assert_eq!(snapshots.get(), 3);
    }

    #[test]
    fn failed_lookup_retries_after_cooldown() {
      let mut cache = ForegroundLookup::default();
      let owner = test_owner();
      let now = Instant::now();

      cache.resolve(owner, now, |_| None);
      cache.resolve(owner, now + Duration::from_millis(250), |_| {
        panic!("retried too soon")
      });
      assert!(cache.cached.as_ref().unwrap().name.is_none());
      cache.resolve(owner, now + RETRY_DELAY, |_| Some("game.exe".into()));
      assert_eq!(
        cache.cached.as_ref().unwrap().name.as_deref(),
        Some("game.exe")
      );
    }

    #[test]
    fn an_exited_owner_invalidates_the_same_window_and_ids() {
      let (id_tx, id_rx) = std::sync::mpsc::channel();
      let (stop_tx, stop_rx) = std::sync::mpsc::channel();
      let worker = std::thread::spawn(move || {
        id_tx.send(test_owner()).unwrap();
        stop_rx.recv().unwrap();
      });
      let owner = id_rx.recv().unwrap();
      let now = Instant::now();
      let mut cache = ForegroundLookup::default();
      cache.resolve(owner, now, |_| Some("game.exe".into()));

      stop_tx.send(()).unwrap();
      worker.join().unwrap();

      assert!(!cache.cached.as_ref().unwrap().is_current(owner, now));
      cache.resolve(owner, now, |_| None);
      assert!(cache.cached.as_ref().unwrap().name.is_none());
    }

    #[test]
    fn public_process_list_returns_current_executable() {
      let expected = std::env::current_exe().unwrap();
      let expected = expected.file_name().unwrap().to_string_lossy();
      let actual = snapshot_name(std::process::id()).unwrap();
      assert!(
        actual.eq_ignore_ascii_case(&expected),
        "{actual} != {expected}"
      );
    }
  }

  pub fn windows() -> Vec<String> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
      if IsWindowVisible(hwnd) != 0 {
        if let Some(name) = executable(hwnd) {
          // EnumWindows calls this synchronously while names is alive.
          (*(data as *mut Vec<String>)).push(name);
        }
      }
      1
    }
    let mut names: Vec<String> = Vec::new();
    unsafe {
      EnumWindows(Some(collect), &mut names as *mut _ as LPARAM);
    }
    names.sort_by_cached_key(|s| s.to_lowercase());
    names.dedup_by(|a, b| a.to_lowercase() == b.to_lowercase());
    names
  }

  pub fn set_visible(hwnd: HWND, visible: bool) {
    unsafe {
      if (IsWindowVisible(hwnd) != 0) != visible {
        ShowWindowAsync(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn interacting_with_hud_preserves_only_the_current_allowed_game() {
    use Foreground::*;
    let mut visibility = Visibility::default();
    let mut filter = Filter {
      enabled: true,
      games: vec!["game.exe".into()],
    };

    assert!(!visibility.update(&filter, Hud));
    assert!(visibility.update(&filter, App("GAME.exe")));
    assert!(visibility.update(&filter, Hud));
    assert!(!visibility.update(&filter, App("browser.exe")));
    assert!(!visibility.update(&filter, Hud));

    assert!(visibility.update(&filter, App("game.exe")));
    assert!(!visibility.update(&filter, Other)); // Settings or an unknown window.
    assert!(!visibility.update(&filter, Hud));
    assert!(visibility.update(&filter, App("game.exe")));

    filter.games.clear();
    assert!(!visibility.update(&filter, Hud));
    assert!(!visibility.update(&filter, App("game.exe")));
  }

  #[test]
  fn manual_mode_does_not_keep_an_allowed_game_for_the_next_enable() {
    use Foreground::*;
    let mut visibility = Visibility::default();
    let mut filter = Filter {
      enabled: true,
      games: vec!["game.exe".into()],
    };

    assert!(visibility.update(&filter, App("game.exe")));
    filter.enabled = false;
    assert!(visibility.update(&filter, Other));
    filter.enabled = true;
    assert!(!visibility.update(&filter, Hud));
  }

  #[test]
  fn missing_settings_are_silent_and_valid_settings_are_loaded() {
    let missing = load_filter(Err(std::io::ErrorKind::NotFound.into()), |message| {
      panic!("unexpected warning: {message}");
    });
    assert!(!missing.enabled && missing.games.is_empty());

    let valid = load_filter(
      Ok(br#"{"enabled":true,"games":["game.exe"]}"#.to_vec()),
      |message| panic!("unexpected warning: {message}"),
    );
    assert!(valid.enabled);
    assert_eq!(valid.games, ["game.exe"]);
  }

  #[test]
  fn warns_on_corruption_and_read_errors_without_logging_private_details() {
    let mut warnings = Vec::new();
    let invalid = load_filter(Ok(br#"{"enabled":"private-value"}"#.to_vec()), |message| {
      warnings.push(message.to_owned());
    });
    let unreadable = load_filter(
      Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "private-path",
      )),
      |message| warnings.push(message.to_owned()),
    );
    assert!(!invalid.enabled && invalid.games.is_empty());
    assert!(!unreadable.enabled && unreadable.games.is_empty());
    assert_eq!(
      warnings,
      [
        "Could not parse foreground game settings (Data)",
        "Could not read foreground game settings (PermissionDenied)"
      ]
    );
  }

  #[test]
  fn foreground_only() {
    let mut filter = Filter::default();
    assert!(filter.allows(None));
    filter.enabled = true;
    assert!(!filter.allows(Some("NMS.exe")));
    filter.games.push("NMS.exe".into());
    assert!(filter.allows(Some("nms.EXE")));
    assert!(!filter.allows(Some("otherNMS.exe")));
    assert!(!filter.allows(None));
    filter.enabled = false;
    assert!(filter.allows(Some("other.exe")));
  }
}
