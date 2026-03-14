# ka9q-play — QML Resource Path Fix + Tracing

**Date:** 2026-03-14

## Changes

### Fixed: QML resource path

cxx-qt-build 0.8 embeds QML files with the **full source-relative path** as
the resource alias, not just the filename.  A file specified as
`"qml/main.qml"` is aliased as `qml/main.qml` under the module prefix, so the
correct runtime URL is:

```
qrc:/qt/qml/com/ka9qplay/qml/main.qml
```

(not `qrc:/qt/qml/com/ka9qplay/main.qml` as used previously).

### Added: tracing in `main.rs`

`tracing::info!` calls added for startup, QML load, event-loop entry, and
exit-code reporting. `RUST_LOG=debug` can be set to increase verbosity from
the receiver thread.

## Additional Runtime Packages (Ubuntu 24.04)

The Qt6 QML runtime modules are split into separate `qml6-module-*` packages
and must be installed separately from the development headers:

```bash
sudo apt-get install \
  qml6-module-qtquick \
  qml6-module-qtquick-controls \
  qml6-module-qtquick-layouts \
  qml6-module-qtquick-templates \
  qml6-module-qtqml-workerscript \
  qml6-module-qtquick-window
```
