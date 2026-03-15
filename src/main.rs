//! ka9q-play — listen to ka9q-radio multicast PCM streams via PulseAudio.
//!
//! Entry point: initialises the Rust tracing subscriber, installs a Qt
//! message handler so all Qt/QML log output flows through `tracing`, then
//! hands control to Qt's event loop.

mod bridge;
mod network;

use cxx_qt_lib::{QGuiApplication, QQmlApplicationEngine, QUrl};
use tracing::info;

// ── Qt → tracing bridge ──────────────────────────────────────────────────────

extern "C" {
    /// Defined in src/qt_message_handler.cpp.
    /// Installs a Qt message handler that calls [`ka9q_qt_log`] for every
    /// qDebug / qInfo / qWarning / qCritical / qFatal message.
    fn install_qt_message_handler();
}

/// Callback invoked by the C++ Qt message handler.
///
/// `level` maps to `QtMsgType`: 0=Debug, 4=Info, 1=Warning, 2=Critical, 3=Fatal.
///
/// # Safety
///
/// Called from Qt's C++ internals with a valid, null-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ka9q_qt_log(level: i32, msg: *const std::ffi::c_char) {
    if msg.is_null() {
        return;
    }
    // SAFETY: Qt guarantees the pointer is a valid C string for the call duration.
    let s = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy();
    match level {
        0 => tracing::debug!(target: "qt", "{s}"), // QtDebugMsg
        1 => tracing::warn!(target: "qt", "{s}"),  // QtWarningMsg
        2 => tracing::error!(target: "qt", "{s}"), // QtCriticalMsg
        3 => tracing::error!(target: "qt", "[FATAL] {s}"), // QtFatalMsg
        4 => tracing::info!(target: "qt", "{s}"),  // QtInfoMsg
        _ => tracing::debug!(target: "qt", "{s}"),
    }
}

// ── Entry point ──────────────────────────────────────────────────────────────

fn main() {
    // Load .env (if present) before anything else so env vars are available
    // to Qt property defaults and tracing configuration.  Silently ignored
    // when the file does not exist (typical in production).
    dotenvy::dotenv().ok();

    // Initialise structured logging; RUST_LOG controls the filter level.
    // Default to "info" if the variable is not set.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Install the Qt message handler *before* QGuiApplication is constructed
    // so that even early Qt startup messages flow through tracing.
    // SAFETY: called once before any Qt objects exist; the handler is a plain
    // static function and requires no synchronisation.
    unsafe { install_qt_message_handler() };

    info!("Starting ka9q-play");

    // QGuiApplication reads argc/argv from the OS internally.
    // new() returns a UniquePtr<QGuiApplication>; exec() needs pin_mut().
    let mut app = QGuiApplication::new();

    // QQmlApplicationEngine also returns UniquePtr; load() needs pin_mut().
    let mut engine = QQmlApplicationEngine::new();

    // cxx-qt-build embeds the QML file as a Qt resource.  The alias within
    // the prefix preserves the source path relative to the crate root, so
    // "qml/main.qml" maps to:
    //   qrc:/qt/qml/com/ka9qplay/qml/main.qml
    let url = QUrl::from("qrc:/qt/qml/com/ka9qplay/qml/main.qml");
    info!("Loading QML from {url}");
    engine.pin_mut().load(&url);

    // Enter Qt's event loop; returns when the last window is closed.
    info!("Entering Qt event loop");
    let exit_code = app.pin_mut().exec();
    info!("Exiting with code {exit_code}");
    std::process::exit(exit_code);
}
