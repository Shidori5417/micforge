mod app;
mod config;
mod graph;
mod history;
mod i18n;
mod preset;
mod theme;
mod ui;

use std::io::stdout;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use micforge_audio::AudioEngine;
use micforge_dsp::params::{ParamId, ParamStore};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use i18n::{l, tr};

/// Hedef ekran yenileme aralığı (~30 FPS).
const FRAME: Duration = Duration::from_millis(33);

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture);
}

/// Geçerli kullanıcının UID'si (Linux `/proc/self` üzerinden).
#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Kullanıcıya özel (`0o700`) bir dizin hazırlar ve sahiplik/izinlerini doğrular.
fn ensure_private_dir(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        if let Err(e) = builder.create(dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(tr!(
                format!("Kilit dizini oluşturulamadı ({}): {e}", dir.display()),
                format!("Could not create lock directory ({}): {e}", dir.display())
            ));
        }
        let meta = std::fs::symlink_metadata(dir).map_err(|e| {
            tr!(
                format!("Kilit dizini okunamadı ({}): {e}", dir.display()),
                format!("Could not inspect lock directory ({}): {e}", dir.display())
            )
        })?;
        let owned = current_uid().is_none_or(|uid| meta.uid() == uid);
        if meta.file_type().is_symlink() || !meta.is_dir() || !owned || (meta.mode() & 0o077 != 0) {
            return Err(tr!(
                format!("Kilit dizini güvenli değil: {}", dir.display()),
                format!("Lock directory is not safe: {}", dir.display())
            ));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(|e| {
            tr!(
                format!("Kilit dizini oluşturulamadı ({}): {e}", dir.display()),
                format!("Could not create lock directory ({}): {e}", dir.display())
            )
        })?;
    }
    Ok(())
}

/// Kilit dosyasının konumunu belirler: önce `XDG_RUNTIME_DIR`, yoksa kullanıcı
/// önbellek dizini, o da yoksa `0o700` izinli özel alt dizin.
fn lock_file_path() -> Result<std::path::PathBuf, String> {
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return Ok(std::path::PathBuf::from(d).join("micforge.lock"));
    }
    if let Some(cache) = dirs::cache_dir() {
        let dir = cache.join("micforge");
        std::fs::create_dir_all(&dir).map_err(|e| {
            tr!(
                format!("Kilit dizini oluşturulamadı ({}): {e}", dir.display()),
                format!("Could not create lock directory ({}): {e}", dir.display())
            )
        })?;
        return Ok(dir.join("micforge.lock"));
    }
    #[cfg(unix)]
    let dir_name = match current_uid() {
        Some(uid) => format!("micforge-{uid}"),
        None => "micforge".to_string(),
    };
    #[cfg(not(unix))]
    let dir_name = "micforge";
    let dir = std::env::temp_dir().join(dir_name);
    ensure_private_dir(&dir)?;
    Ok(dir.join("micforge.lock"))
}

/// Kilit dosyasını kesmeden (`O_TRUNC` olmadan) açar, sembolik bağları reddeder
/// ve özel kilit alır.
fn acquire_lock(path: &std::path::Path) -> Result<std::fs::File, String> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(tr!(
            format!("Kilit dosyası güvenli değil: {}", path.display()),
            format!("Lock file is not safe: {}", path.display())
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|e| {
        tr!(
            format!("Kilit dosyası açılamadı ({}): {e}", path.display()),
            format!("Could not open lock file ({}): {e}", path.display())
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().map_err(|e| {
            tr!(
                format!("Kilit dosyası doğrulanamadı ({}): {e}", path.display()),
                format!("Could not verify lock file ({}): {e}", path.display())
            )
        })?;
        let owned = current_uid().is_none_or(|uid| meta.uid() == uid);
        if !meta.is_file() || !owned {
            return Err(tr!(
                format!("Kilit dosyası güvenli değil: {}", path.display()),
                format!("Lock file is not safe: {}", path.display())
            ));
        }
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(l(
            "MicForge zaten çalışıyor (başka bir terminalde açık olabilir).",
            "MicForge is already running (it may be open in another terminal).",
        )
        .into()),
        Err(std::fs::TryLockError::Error(e)) => Err(tr!(
            format!("Kilit alınamadı: {e}"),
            format!("Could not acquire lock: {e}")
        )),
    }
}

/// Aynı anda tek MicForge: ikinci örnek aynı adla ikinci bir sanal mikrofon açardı.
/// Kilit süreç bitince (çökme dahil) çekirdek tarafından bırakılır.
fn single_instance_lock() -> Result<std::fs::File, String> {
    let path = lock_file_path()?;
    acquire_lock(&path)
}

/// Sinyal geldikten sonra ana döngünün ve temizlik aşamasının bitmesini bekler.
/// Temizlik güvenle tamamlanırsa `false`, takılma olursa zorla çıkış için `true` döner.
fn signal_watchdog(
    term: &AtomicBool,
    loop_exited: &AtomicBool,
    cleanup_done: &AtomicBool,
    loop_timeout: Duration,
    cleanup_timeout: Duration,
) -> bool {
    term.store(true, Ordering::Release);
    let step = Duration::from_millis(25);
    let start = Instant::now();
    while !loop_exited.load(Ordering::Acquire) {
        if cleanup_done.load(Ordering::Acquire) {
            return false;
        }
        if start.elapsed() >= loop_timeout {
            return true;
        }
        std::thread::sleep(step);
    }
    // Ana döngü bitti: config kaydı ve AudioEngine::shutdown için ek süre tanı.
    let cleanup_start = Instant::now();
    while !cleanup_done.load(Ordering::Acquire) {
        if cleanup_start.elapsed() >= cleanup_timeout {
            return true;
        }
        std::thread::sleep(step);
    }
    false
}

fn handle_cli_args() {
    let Some(arg) = std::env::args().nth(1) else {
        return;
    };
    match arg.as_str() {
        "-h" | "--help" => {
            println!("micforge {}", env!("CARGO_PKG_VERSION"));
            println!(
                "{}",
                l(
                    "PipeWire için gerçek zamanlı mikrofon işleme TUI arayüzü.\n\nKullanım: micforge [SEÇENEK]\n\nSeçenekler:\n  -h, --help     Yardımı göster ve çık\n  -V, --version  Sürümü göster ve çık",
                    "Real-time microphone processing TUI for PipeWire.\n\nUsage: micforge [OPTION]\n\nOptions:\n  -h, --help     Show help and exit\n  -V, --version  Show version and exit"
                )
            );
            std::process::exit(0);
        }
        "-V" | "--version" => {
            println!("micforge {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        other => {
            eprintln!(
                "micforge: {}",
                tr!(
                    format!("bilinmeyen seçenek: {other} (yardım için --help)"),
                    format!("unknown option: {other} (see --help)")
                )
            );
            std::process::exit(2);
        }
    }
}

fn main() {
    // Config okunmadan önceki iletiler (kilit, bozuk config uyarısı) sistem dilinde.
    i18n::set_en(i18n::resolve(None));
    handle_cli_args();
    let _lock = match single_instance_lock() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("micforge: {e}");
            std::process::exit(1);
        }
    };
    let (config, warning) = config::load();

    // Kayıtlı parametreleri yükle (bilinmeyen anahtarlar yok sayılır, değerler sıkıştırılır).
    let params = Arc::new(ParamStore::default());
    for (key, v) in &config.params {
        if let Some(id) = ParamId::from_key(key) {
            params.set(id, *v);
        }
    }

    // Monitor her açılışta kapalı başlar (hoparlörde ani geri besleme olmasın).
    params.set(ParamId::MonitorOn, 0.0);

    // Kayıtlı modül sırası (geçersizse varsayılan).
    if let Some(o) = config.chain_order.as_deref().and_then(app::order_from_keys) {
        params.set_order(&o);
    }

    // Ses motoru terminal ayarlanmadan önce başlar: PipeWire yoksa düz hata yazılır.
    // (Motor hataları şimdilik yalnızca Türkçe.)
    i18n::set_en(i18n::resolve(config.language.as_deref()));
    let engine = match AudioEngine::start(
        config.last_device.clone(),
        params.clone(),
        config.out_channels(),
    ) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("micforge: {e}");
            std::process::exit(1);
        }
    };

    // SIGTERM / SIGINT / SIGHUP: döngüden temiz çık (sanal mikrofon kaldırılır).
    // Terminal kapanınca (SIGHUP) crossterm okuması bloklanıp/dönüp bayrağı hiç
    // görmeyebilir; bu yüzden bekçi thread süre dolunca süreci sonlandırır.
    // Süreç bitince PipeWire sanal mikrofonu kendiliğinden kaldırır.
    let term = Arc::new(AtomicBool::new(false));
    let loop_exited = Arc::new(AtomicBool::new(false));
    let cleanup_done = Arc::new(AtomicBool::new(false));
    match signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ]) {
        Ok(mut signals) => {
            let term = term.clone();
            let loop_exited = loop_exited.clone();
            let cleanup_done = cleanup_done.clone();
            std::thread::spawn(move || {
                if signals.forever().next().is_some()
                    && signal_watchdog(
                        &term,
                        &loop_exited,
                        &cleanup_done,
                        Duration::from_millis(1500),
                        Duration::from_secs(5),
                    )
                {
                    restore_terminal();
                    std::process::exit(130);
                }
            });
        }
        Err(e) => eprintln!(
            "micforge: {}",
            tr!(
                format!("sinyal işleyici kurulamadı: {e}"),
                format!("could not install signal handler: {e}")
            )
        ),
    }

    // Panic'te terminali geri yükle. Süreç bitince PipeWire istemcinin
    // düğümlerini (sanal mikrofon dahil) kendiliğinden kaldırır.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    if let Err(e) = run(engine, params, config, warning, &term, &loop_exited) {
        cleanup_done.store(true, Ordering::Release);
        restore_terminal();
        eprintln!("micforge: {e}");
        std::process::exit(1);
    }
    cleanup_done.store(true, Ordering::Release);
}

fn run(
    engine: AudioEngine,
    params: Arc<ParamStore>,
    config: config::Config,
    warning: Option<String>,
    term: &AtomicBool,
    loop_exited: &AtomicBool,
) -> anyhow::Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut app = app::App::new(engine, params, config, warning);
    app.init_profiles();
    app.init_presets();

    let mut next_frame = Instant::now();
    while !app.quit && !term.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= next_frame {
            app.tick();
            terminal.draw(|f| ui::draw(f, &mut app))?;
            next_frame = now + FRAME;
        }
        let timeout = next_frame.saturating_duration_since(Instant::now());
        if event::poll(timeout)? {
            app.handle(event::read()?);
            // Girdiden sonra hemen yeniden çiz.
            next_frame = Instant::now();
        }
    }

    loop_exited.store(true, Ordering::Release);
    restore_terminal();
    app.save_config();
    // `app` düşünce AudioEngine kapanır ve sanal mikrofon kaldırılır.
    drop(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_lock_is_exclusive_and_does_not_truncate() {
        let dir = std::env::temp_dir().join(format!("micforge-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        let path = dir.join("micforge.lock");
        std::fs::write(&path, "keep").unwrap();

        let lock = acquire_lock(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
        assert!(acquire_lock(&path).is_err());

        drop(lock);
        assert!(acquire_lock(&path).is_ok());

        #[cfg(unix)]
        {
            let link = dir.join("sym.lock");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(acquire_lock(&link).is_err());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signal_watchdog_waits_for_cleanup_and_forces_on_hang() {
        // Temiz çıkış: ana döngü bitince temizlik süresini bekler ve zorla çıkmaz.
        let term = Arc::new(AtomicBool::new(false));
        let loop_exited = Arc::new(AtomicBool::new(false));
        let cleanup_done = Arc::new(AtomicBool::new(false));
        let (t2, l2, c2) = (term.clone(), loop_exited.clone(), cleanup_done.clone());
        let h = std::thread::spawn(move || {
            while !t2.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            l2.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(60));
            c2.store(true, Ordering::Release);
        });
        assert!(!signal_watchdog(
            &term,
            &loop_exited,
            &cleanup_done,
            Duration::from_millis(40),
            Duration::from_millis(300),
        ));
        h.join().unwrap();

        // Kilitli döngü: süre dolunca zorla çıkış ister.
        let term = AtomicBool::new(false);
        let loop_exited = AtomicBool::new(false);
        let cleanup_done = AtomicBool::new(false);
        assert!(signal_watchdog(
            &term,
            &loop_exited,
            &cleanup_done,
            Duration::from_millis(40),
            Duration::from_millis(40),
        ));
    }
}
