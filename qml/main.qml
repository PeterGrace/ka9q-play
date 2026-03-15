import QtQuick 2.15
import QtQuick.Controls 2.15
import QtQuick.Layouts 1.15
import com.ka9qplay 1.0

ApplicationWindow {
    id: root
    title: "ka9q-play"
    width: 520
    height: 340
    minimumWidth: 420
    minimumHeight: 310
    visible: true

    // ── Backend QObject (defined in src/bridge.rs) ───────────────────────
    // cxx-qt registers KaRadioPlayer as a QML element via #[qml_element].
    // Properties:  player.connected  (bool)
    //              player.status     (string)
    //              player.volume     (real)
    // Invokables:  player.connect_stream(addr, sourceIp, ssrc, port, sampleRate, channels, codec)
    //              player.disconnect_stream()
    //              player.set_volume_slot(volume)
    KaRadioPlayer {
        id: player
    }

    // ── Main layout ──────────────────────────────────────────────────────
    ColumnLayout {
        anchors {
            fill: parent
            margins: 14
        }
        spacing: 10

        // ── Stream parameters ─────────────────────────────────────────────
        GroupBox {
            title: "Stream"
            Layout.fillWidth: true

            GridLayout {
                columns: 4
                rowSpacing: 6
                columnSpacing: 8
                anchors.fill: parent

                Label { text: "Group:" }
                TextField {
                    id: addrField
                    text: player.env_group
                    placeholderText: "239.x.x.x or hostname"
                    Layout.fillWidth: true
                    Layout.columnSpan: 3
                    enabled: !player.connected
                }

                // IGMPv3 source-specific multicast: leave blank for IGMPv2 ASM
                Label { text: "Source IP:" }
                TextField {
                    id: sourceField
                    text: player.env_source
                    placeholderText: "x.x.x.x or hostname  (blank = any)"
                    Layout.fillWidth: true
                    Layout.columnSpan: 3
                    enabled: !player.connected
                }

                // SSRC filter: decimal or 0x-prefixed hex; leave blank to accept all SSRCs
                Label { text: "SSRC:" }
                TextField {
                    id: ssrcField
                    text: player.env_ssrc
                    placeholderText: "decimal or 0x…  (blank = any)"
                    Layout.fillWidth: true
                    Layout.columnSpan: 3
                    enabled: !player.connected
                }

                Label { text: "Port:" }
                TextField {
                    id: portField
                    text: player.env_port
                    inputMethodHints: Qt.ImhDigitsOnly
                    enabled: !player.connected
                    Layout.preferredWidth: 70
                }

                Label { text: "Rate (Hz):" }
                TextField {
                    id: rateField
                    text: player.env_rate
                    inputMethodHints: Qt.ImhDigitsOnly
                    enabled: !player.connected
                    Layout.preferredWidth: 80
                }
            }
        }

        // ── Channels / Codec / Connect ────────────────────────────────────
        RowLayout {
            Layout.fillWidth: true
            spacing: 8

            Label { text: "Channels:" }
            ComboBox {
                id: chCombo
                // Index 0 → 1 channel (mono), index 1 → 2 channels (stereo)
                model: ["Mono (1)", "Stereo (2)"]
                currentIndex: player.env_channels
                enabled: !player.connected
            }

            Label { text: "Codec:" }
            ComboBox {
                id: codecCombo
                // Index 0 → L16 (raw PCM), index 1 → Opus (compressed)
                model: ["L16", "Opus"]
                currentIndex: player.env_codec
                enabled: !player.connected
            }

            Item { Layout.fillWidth: true }

            Button {
                id: connectBtn
                text: player.connected ? "Disconnect" : "Connect"
                highlighted: !player.connected
                onClicked: {
                    if (player.connected) {
                        player.disconnect_stream()
                    } else {
                        // parseInt returns NaN on empty input → fall back to defaults
                        var port  = parseInt(portField.text) || 7355
                        var rate  = parseInt(rateField.text) || 48000
                        var ch    = chCombo.currentIndex + 1
                        var codec = codecCombo.currentIndex
                        player.connect_stream(addrField.text, sourceField.text, ssrcField.text, port, rate, ch, codec)
                    }
                }
            }
        }

        // ── Volume slider ─────────────────────────────────────────────────
        RowLayout {
            Layout.fillWidth: true
            spacing: 8

            Label { text: "Volume:" }
            Slider {
                id: volSlider
                from: 0.0
                to: 1.0
                value: 1.0
                stepSize: 0.01
                Layout.fillWidth: true
                // Propagate slider movement to PulseAudio via the Rust slot.
                onMoved: player.set_volume_slot(value)
            }
            Label {
                text: Math.round(volSlider.value * 100) + "%"
                Layout.minimumWidth: 36
                horizontalAlignment: Text.AlignRight
            }
        }

        // ── Status bar ────────────────────────────────────────────────────
        Rectangle {
            Layout.fillWidth: true
            height: 30
            radius: 4
            color:        player.connected ? "#d4edda" : "#f8f9fa"
            border.color: player.connected ? "#28a745" : "#ced4da"

            Label {
                anchors.centerIn: parent
                text: "Status: " + player.status
                color: player.connected ? "#155724" : "#495057"
                font.pixelSize: 13
            }
        }

        // Spacer so controls stay near the top on taller windows.
        Item { Layout.fillHeight: true }
    }
}
