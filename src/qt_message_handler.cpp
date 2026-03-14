// Redirect Qt's logging (qDebug/qInfo/qWarning/qCritical/qFatal) to Rust tracing.
//
// Qt's message handler fires for every internal Qt log message, including
// QML load errors that would otherwise appear as bare text on stderr.

#include <QtCore/qlogging.h>
#include <QtCore/qstring.h>

// Rust callback declared with #[no_mangle] extern "C" in src/main.rs.
// level: 0=Debug, 1=Warning, 2=Critical, 3=Fatal, 4=Info
extern "C" void ka9q_qt_log(int level, const char* msg);

static void qtMessageHandler(QtMsgType type,
                              const QMessageLogContext& /*ctx*/,
                              const QString& message)
{
    // Convert QString → UTF-8 bytes; the QByteArray lives until end of scope.
    QByteArray utf8 = message.toUtf8();
    ka9q_qt_log(static_cast<int>(type), utf8.constData());
}

extern "C" void install_qt_message_handler()
{
    qInstallMessageHandler(qtMessageHandler);
}
