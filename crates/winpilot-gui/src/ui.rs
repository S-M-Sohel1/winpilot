//! Slint windows: the floating bar and the settings window.

slint::slint! {
    #[edition = "1.19"]
    import { LineEdit, Button, CheckBox, Palette, AboutSlint } from "std-widgets.slint";

    export component Bar inherits Window {
        title: "winpilot";
        no-frame: true;
        always-on-top: true;
        width: 520px;
        height: 170px;
        background: #1e1f24;
        init => { Palette.color-scheme = ColorScheme.dark; }

        in-out property <string> task;
        in property <string> status: "Ready. Type a task, or hold the hotkey and speak.";
        in property <string> log;
        in property <bool> busy;
        in property <bool> listening;
        // true once there's an earlier task to follow up on
        in property <bool> follow-up;
        // set by the hotkey thread
        callback run(string);
        callback stop();
        callback new-conversation();
        callback open-settings();
        callback hide-bar();
        callback drag(length, length);

        VerticalLayout {
            padding: 8px;
            spacing: 6px;
            HorizontalLayout {
                spacing: 6px;
                TouchArea {
                    width: 16px;
                    mouse-cursor: move;
                    moved => {
                        if (self.pressed) {
                            root.drag(self.mouse-x - self.pressed-x, self.mouse-y - self.pressed-y);
                        }
                    }
                    Text { text: "⠿"; color: #8a8f98; font-size: 16px; vertical-alignment: center; horizontal-alignment: center; }
                }
                VerticalLayout {
                    alignment: center;
                    Rectangle {
                        width: 10px;
                        height: 10px;
                        border-radius: 5px;
                        background: root.listening ? #e5484d : root.busy ? #f5a524 : #30a46c;
                    }
                }
                LineEdit {
                    accessible-label: "Task";
                    placeholder-text: root.busy ? "Change or add something, then Enter" : root.follow-up ? "Follow up, or press New" : "Type a task and press Enter";
                    text <=> root.task;
                    accepted(t) => { root.run(t); }
                }
                Button {
                    text: root.busy ? "Stop" : "Go";
                    clicked => {
                        if (root.busy) { root.stop(); } else { root.run(root.task); }
                    }
                }
                Button { text: "New"; enabled: !root.busy && root.follow-up; clicked => { root.new-conversation(); } }
                Button { text: "Settings"; clicked => { root.open-settings(); } }
                Button { text: "—"; clicked => { root.hide-bar(); } }
            }
            Text {
                text: root.listening ? "Listening… release the key when you're done." : root.status;
                color: #e6e6e6;
                font-size: 12px;
                wrap: word-wrap;
                overflow: elide;
                height: 32px;
            }
            Rectangle {
                background: #15161a;
                border-radius: 4px;
                clip: true;
                min-height: 76px;
                Text {
                    x: 6px;
                    y: 4px;
                    width: parent.width - 12px;
                    height: parent.height - 8px;
                    text: root.log;
                    color: #9aa0a6;
                    font-size: 11px;
                    wrap: word-wrap;
                    overflow: elide;
                    vertical-alignment: bottom;
                }
            }
        }
    }

    export component SettingsWindow inherits Window {
        title: "winpilot settings";
        width: 520px;
        background: #1e1f24;
        init => { Palette.color-scheme = ColorScheme.dark; }

        in-out property <string> llm-url;
        in-out property <string> llm-model;
        in-out property <string> llm-key;
        in property <bool> llm-key-saved;
        in-out property <bool> vision;
        in-out property <string> stt-url;
        in-out property <string> stt-model;
        in-out property <string> stt-key;
        in property <bool> stt-key-saved;
        in-out property <string> hotkey;
        in-out property <string> max-steps;
        in property <string> message;
        callback save();
        callback close-window();

        VerticalLayout {
            padding: 14px;
            spacing: 8px;
            Text { text: "AI model (any OpenAI-compatible API with tool calling)"; color: #ffffff; font-weight: 700; }
            GridLayout {
                spacing: 6px;
                Row {
                    Text { text: "Base URL"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "AI base URL"; text <=> root.llm-url; }
                }
                Row {
                    Text { text: "Model"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "AI model"; text <=> root.llm-model; }
                }
                Row {
                    Text { text: "API key"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "AI API key";
                        input-type: password;
                        placeholder-text: root.llm-key-saved ? "saved in Credential Manager (leave empty to keep)" : "not set";
                        text <=> root.llm-key;
                    }
                }
            }
            CheckBox { text: "The model can see images (send screenshots)"; checked <=> root.vision; }
            Text { text: "Speech to text (any OpenAI-compatible transcription API)"; color: #ffffff; font-weight: 700; }
            GridLayout {
                spacing: 6px;
                Row {
                    Text { text: "Base URL"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "Speech base URL"; text <=> root.stt-url; }
                }
                Row {
                    Text { text: "Model"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "Speech model"; text <=> root.stt-model; }
                }
                Row {
                    Text { text: "API key"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "Speech API key";
                        input-type: password;
                        placeholder-text: root.stt-key-saved ? "saved in Credential Manager (leave empty to keep)" : "not set";
                        text <=> root.stt-key;
                    }
                }
            }
            GridLayout {
                spacing: 6px;
                Row {
                    Text { text: "Hold to talk"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "Hold to talk key"; text <=> root.hotkey; placeholder-text: "right ctrl, right alt, f8 ..."; }
                }
                Row {
                    Text { text: "Max steps"; color: #cfd3d8; vertical-alignment: center; width: 96px; }
                    LineEdit {
                        accessible-label: "Max steps"; text <=> root.max-steps; input-type: number; }
                }
            }
            Text { text: root.message; color: #f5a524; wrap: word-wrap; }
            HorizontalLayout {
                alignment: end;
                spacing: 6px;
                Button { text: "Close"; clicked => { root.close-window(); } }
                Button { text: "Save"; primary: true; clicked => { root.save(); } }
            }
        }
    }

    export component AboutWindow inherits Window {
        title: "About winpilot";
        width: 380px;
        background: #1e1f24;
        init => { Palette.color-scheme = ColorScheme.dark; }
        in property <string> version;
        callback close-window();
        VerticalLayout {
            padding: 16px;
            spacing: 10px;
            Text { text: "winpilot " + root.version; color: #ffffff; font-size: 18px; font-weight: 700; }
            Text {
                text: "Control Windows apps by typing or speaking. Open source under the MIT license.";
                color: #cfd3d8;
                wrap: word-wrap;
            }
            AboutSlint { }
            HorizontalLayout {
                alignment: end;
                Button { text: "Close"; clicked => { root.close-window(); } }
            }
        }
    }
}
