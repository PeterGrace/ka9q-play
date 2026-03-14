// build.rs — invoked by Cargo before compiling the crate.
//
// cxx-qt-build drives two jobs:
//  1. Parses `#[cxx_qt::bridge]` in src/bridge.rs and emits the matching C++ files.
//  2. Registers the QML module so that `qrc:/qt/qml/com/ka9qplay/main.qml` is
//     compiled into the binary as a Qt resource.

use cxx_qt_build::{CxxQtBuilder, QmlModule};

fn main() {
    CxxQtBuilder::new_qml_module(
        QmlModule::new("com.ka9qplay")
            .version(1, 0)
            .qml_files(["qml/main.qml"]),
    )
    // File that contains the #[cxx_qt::bridge] declaration.
    .file("src/bridge.rs")
    // Small C++ shim that installs a Qt message handler and calls back into
    // the Rust `ka9q_qt_log` function for every qDebug/qWarning/etc. message.
    .cpp_file("src/qt_message_handler.cpp")
    .build();
}
