#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod audio;
#[cfg(windows)]
mod mouse_hook;
mod recognition;
#[cfg(windows)]
mod win;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InputMethod {
    #[default]
    SendInputUnicode,
    PostMessageChar,
    Clipboard,
    Auto,
}

impl InputMethod {
    fn label(self) -> &'static str {
        match self {
            Self::SendInputUnicode => "SendInput (KEYEVENTF_UNICODE)",
            Self::PostMessageChar => "PostMessage (WM_CHAR)",
            Self::Clipboard => "Clipboard (Ctrl+V)",
            Self::Auto => "Автоопределение",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AppRule {
    #[serde(default)]
    enabled: bool,
    #[serde(default, alias = "open_chat_before_send")]
    auto_open_chat: bool,
    #[serde(default = "default_auto_send_enter")]
    auto_send_enter: bool,
    #[serde(default = "default_focus_key")]
    focus_key: String,
    #[serde(default)]
    input_method: InputMethod,
}

fn default_auto_send_enter() -> bool {
    true
}

fn default_focus_key() -> String {
    "T".into()
}

impl Default for AppRule {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_open_chat: false,
            auto_send_enter: true,
            focus_key: default_focus_key(),
            input_method: InputMethod::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct PhraseCorrection {
    recognized: String,
    replacement: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Settings {
    rules: BTreeMap<String, AppRule>,
    send_button: String,
    #[serde(default = "default_capture_button")]
    capture_button: String,
    selected_process: Option<String>,
    #[serde(default)]
    selected_microphone: Option<String>,
    #[serde(default = "default_monitor_filter")]
    monitor_filter_enabled: bool,
    #[serde(default)]
    phrase_corrections: Vec<PhraseCorrection>,
}

fn default_capture_button() -> String {
    "XBUTTON1".into()
}

fn default_monitor_filter() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rules: BTreeMap::new(),
            send_button: "XBUTTON2".into(),
            capture_button: "XBUTTON1".into(),
            selected_process: None,
            selected_microphone: None,
            monitor_filter_enabled: true,
            phrase_corrections: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AppWindow {
    title: String,
    process: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingTarget {
    Send,
    Capture,
}

struct TextVoiceApp {
    settings: Settings,
    windows: Vec<AppWindow>,
    latest_phrase: String,
    raw_phrase: Option<String>,
    correction_pending: bool,
    status: String,
    show_settings: bool,
    show_apps: bool,
    capture_binding: Option<BindingTarget>,
    viewport_state: std::sync::Arc<
        std::sync::Mutex<(
            Settings,
            Vec<AppWindow>,
            Option<BindingTarget>,
            bool,
            bool,
            Vec<String>,
            String,
            bool,
            f32,
            String,
            Option<audio::Monitor>,
        )>,
    >,
    microphone_devices: Vec<String>,
    voice_running: bool,
    system_ready: bool,
    active_capture: Option<audio::AudioCapture>,
    recognition: Option<recognition::Recognition>,
    microphone_level: f32,
    voice_status: String,
    #[cfg(windows)]
    mouse_hook: Option<mouse_hook::MouseHook>,
    #[cfg(windows)]
    hook_events: Option<std::sync::mpsc::Receiver<mouse_hook::MouseAction>>,
}

impl Default for TextVoiceApp {
    fn default() -> Self {
        #[cfg(windows)]
        let (mouse_hook, hook_events, hook_status) = match mouse_hook::MouseHook::start() {
            Ok((hook, events)) => (
                Some(hook),
                Some(events),
                "Боковые кнопки активны только в разрешённых приложениях".to_string(),
            ),
            Err(error) => (
                None,
                None,
                format!("Не удалось активировать боковые кнопки: {error}"),
            ),
        };
        #[cfg(not(windows))]
        let hook_status = "Глобальные кнопки доступны только в Windows".to_string();
        Self {
            settings: Settings::default(),
            windows: Vec::new(),
            latest_phrase: String::new(),
            raw_phrase: None,
            correction_pending: false,
            status: hook_status,
            show_settings: false,
            show_apps: false,
            capture_binding: None,
            viewport_state: std::sync::Arc::new(std::sync::Mutex::new((
                Settings::default(),
                Vec::new(),
                None,
                false,
                false,
                Vec::new(),
                "Микрофонная система ещё не запущена".into(),
                false,
                0.0,
                String::new(),
                None,
            ))),
            microphone_devices: audio::input_devices()
                .map(|d| d.into_iter().map(|d| d.name).collect())
                .unwrap_or_default(),
            voice_running: false,
            system_ready: false,
            active_capture: None,
            recognition: None,
            microphone_level: 0.0,
            voice_status: "Остановлено".into(),
            #[cfg(windows)]
            mouse_hook,
            #[cfg(windows)]
            hook_events,
        }
    }
}

impl eframe::App for TextVoiceApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, self);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        apply_app_theme(ctx);
        if let Ok(state) = self.viewport_state.lock() {
            self.settings = state.0.clone();
            self.windows = state.1.clone();
            self.capture_binding = state.2;
            self.show_settings = state.3;
            self.show_apps = state.4;
            self.microphone_devices = state.5.clone();
            self.microphone_level = state.8;
            if !state.9.is_empty() {
                self.status = state.9.clone();
            }
            self.microphone_level = state
                .10
                .as_ref()
                .map(|m| m.level())
                .unwrap_or(self.microphone_level * 0.88);
        }
        if let Some(recognition) = &self.recognition {
            while let Ok(event) = recognition.try_event() {
                match event {
                    recognition::Event::Status(status) => {
                        self.voice_status = status.clone();
                        self.status = status;
                    }
                    recognition::Event::Phrase(phrase) => {
                        self.raw_phrase = Some(phrase.clone());
                        self.correction_pending = false;
                        match correct_phrase(&phrase, &self.settings.phrase_corrections) {
                            Ok(Some(corrected)) => {
                                self.latest_phrase = corrected;
                                self.correction_pending = false;
                                self.status = format!(
                                    "Исправлено по словарю («{phrase}»). Проверьте фразу перед отправкой."
                                );
                            }
                            Ok(None) => {
                                self.latest_phrase = phrase;
                                self.correction_pending = true;
                                self.status = "Исправьте текст вручную; затем можно сохранить пару для будущего.".into();
                            }
                            Err(error) => {
                                self.latest_phrase = phrase;
                                self.status = error;
                            }
                        }
                    }
                }
            }
        }
        self.voice_running = self.active_capture.is_some();
        ctx.request_repaint_after(std::time::Duration::from_millis(30));
        #[cfg(windows)]
        {
            if let Some(hook) = &self.mouse_hook {
                let allowed = self
                    .settings
                    .rules
                    .iter()
                    .filter(|(_, rule)| rule.enabled)
                    .map(|(process, _)| process.clone())
                    .collect();
                hook.update_config(
                    allowed,
                    binding_code(&self.settings.send_button),
                    binding_code(&self.settings.capture_button),
                    self.capture_binding.is_some(),
                );
            }
            let pending_actions: Vec<_> = self
                .hook_events
                .as_ref()
                .map(|events| std::iter::from_fn(|| events.try_recv().ok()).collect())
                .unwrap_or_default();
            for action in pending_actions {
                match action {
                    mouse_hook::MouseAction::CaptureStart => {
                        if !self.system_ready {
                            self.start_voice_system();
                        }
                        self.start_push_to_talk();
                    }
                    mouse_hook::MouseAction::CaptureEnd => self.finish_push_to_talk(),
                    mouse_hook::MouseAction::Send => self.send_current_phrase(),
                    mouse_hook::MouseAction::Captured(code) => self.apply_captured_binding(code),
                }
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::Frame::new()
                .fill(egui::Color32::from_rgb(23, 29, 42))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .corner_radius(egui::CornerRadius::same(12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.heading("TextVoice");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("⚙").on_hover_text("Настройки").clicked() {
                                self.show_settings = true;
                            }
                            if ui.button("Приложения").clicked() {
                                self.show_apps = true;
                            }
                            let (state_color, state_text) = if self.active_capture.is_some() {
                                (egui::Color32::from_rgb(75, 160, 255), "ЗАПИСЬ")
                            } else if !self.system_ready {
                                (egui::Color32::GRAY, "ВЫКЛЮЧЕНО")
                            } else if self.voice_status.contains("Распознавание") {
                                (egui::Color32::from_rgb(207, 151, 255), "ОБРАБОТКА")
                            } else {
                                (egui::Color32::from_rgb(91, 205, 151), "ГОТОВО")
                            };
                            ui.colored_label(state_color, format!("● {state_text}"));
                        });
                    });
                });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [100.0, 30.0],
                        egui::Button::new(if self.system_ready {
                            "Выключить"
                        } else {
                            "Включить"
                        }),
                    )
                    .clicked()
                {
                    if self.system_ready {
                        self.stop_voice_system();
                    } else {
                        self.start_voice_system();
                    }
                }
                ui.label(if self.active_capture.is_some() {
                    "Удерживайте кнопку · отпустите для распознавания"
                } else if self.voice_status.contains("Распознавание") {
                    "Распознаю фразу…"
                } else {
                    "Удерживайте кнопку записи, затем отпустите"
                });
            });
            ui.add_space(5.0);
            ui.label(&self.status);
            ui.add_space(3.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Последняя фраза");
                    ui.label("· проверьте перед отправкой");
                });
                ui.add_space(4.0);
                ui.add(egui::TextEdit::multiline(&mut self.latest_phrase).desired_rows(3));
            });
            if self.correction_pending {
                ui.small(format!(
                    "Whisper распознал: {}",
                    self.raw_phrase.as_deref().unwrap_or_default()
                ));
                if ui
                    .button("Запомнить исправление для будущих фраз")
                    .clicked()
                {
                    self.remember_correction();
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let send_label =
                    format!("Отправить · {}", binding_label(&self.settings.send_button));
                if ui
                    .add_sized([150.0, 34.0], egui::Button::new(send_label))
                    .clicked()
                {
                    self.send_current_phrase();
                }
                ui.label(format!(
                    "Запись: удерживать {}",
                    binding_label(&self.settings.capture_button)
                ));
            });
            ui.small("Отправка только вручную и только в разрешённое приложение.");
        });

        let viewport_settings = self.viewport_state.clone();
        if let Ok(mut state) = viewport_settings.lock() {
            state.0 = self.settings.clone();
            state.1 = self.windows.clone();
            state.2 = self.capture_binding;
            state.3 = self.show_settings;
            state.4 = self.show_apps;
            state.5 = self.microphone_devices.clone();
            state.6 = self.voice_status.clone();
            state.7 = self.system_ready;
            state.8 = self.microphone_level;
            state.9 = self.status.clone();
        }
        let settings_state = viewport_settings.clone();
        if self.show_settings {
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("textvoice-settings"),
                egui::ViewportBuilder::default()
                    .with_title("TextVoice — Настройки")
                    .with_inner_size([520.0, 540.0]),
                move |ctx, _class| {
                    let mut state = settings_state.lock().unwrap();
                    let (settings, _, capture, show_settings, _, devices, voice_status, system_ready, level, status, monitor) = &mut *state;
                    if !*show_settings {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.heading("Назначение кнопок мыши");
                        ui.label("Нажмите «Назначить», затем нужную кнопку мыши.");
                        ui.horizontal(|ui| {
                            ui.label(format!("Запись: {}", binding_label(&settings.capture_button)));
                            if ui.button(if *capture == Some(BindingTarget::Capture) { "Ожидание…" } else { "Назначить" }).clicked() {
                                *capture = Some(BindingTarget::Capture);
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(format!(
                                "Отправить: {}",
                                binding_label(&settings.send_button)
                            ));
                            if ui
                                .button(if *capture == Some(BindingTarget::Send) {
                                    "Ожидание…"
                                } else {
                                    "Назначить"
                                })
                                .clicked()
                            {
                                *capture = Some(BindingTarget::Send);
                            }
                        });
                        ui.label("Удержание начинает запись; отпускание завершает её и распознаёт фразу.");
                        if capture.is_some() && ui.button("Отменить назначение").clicked()
                        {
                            *capture = None;
                        }
                        if capture.is_some() {
                            ui.colored_label(
                                egui::Color32::YELLOW,
                                "Нажмите кнопку мыши. Текущие действия временно приостановлены.",
                            );
                        }
                        ui.separator();
                        ui.heading("Микрофон");
                        ui.horizontal(|ui| {
                            let selected_label = settings.selected_microphone.as_deref().unwrap_or("Системный микрофон по умолчанию");
                            let enabled = monitor.is_none();
                            egui::ComboBox::from_id_salt("microphone-device")
                                .selected_text(selected_label)
                                .show_ui(ui, |ui| {
                                    if ui.add_enabled(enabled, egui::Button::new("Системный микрофон по умолчанию")).clicked() {
                                        settings.selected_microphone = None;
                                        *voice_status = "Микрофон изменён".into();
                                        *status = "Микрофон изменён; новая запись использует выбранное устройство".into();
                                    }
                                    for device in devices.iter() {
                                        if ui.add_enabled(enabled, egui::Button::new(device).selected(settings.selected_microphone.as_deref() == Some(device))).clicked() {
                                            settings.selected_microphone = Some(device.clone());
                                            *voice_status = "Микрофон изменён".into();
                                        *status = "Микрофон изменён; новая запись использует выбранное устройство".into();
                                        }
                                    }
                                });
                    if ui.button("Обновить").clicked() {
                                match audio::input_devices() {
                                    Ok(found) => {
                                        *devices = found.into_iter().map(|d| d.name).collect();
                                        if settings.selected_microphone.as_ref().is_some_and(|selected| !devices.contains(selected)) {
                                            *status = format!("Выбранный микрофон «{}» не найден; выбор сохранён, автоматического переключения нет", settings.selected_microphone.as_deref().unwrap_or_default());
                                        } else {
                                            *status = "Список микрофонов обновлён".into();
                                        }
                                    }
                                    Err(error) => *status = error,
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut settings.monitor_filter_enabled, "Фильтрация теста микрофона");
                            let testing = monitor.is_some();
                            if ui.button(if testing { "Остановить проверку" } else { "Проверить микрофон" }).clicked() {
                                if testing {
                                    *monitor = None;
                                    *status = "Проверка микрофона остановлена".into();
                                    *level = 0.0;
                                } else {
                                    match audio::start_monitor(settings.selected_microphone.as_deref(), settings.monitor_filter_enabled) {
                                        Ok(active_monitor) => {
                                            *level = active_monitor.level();
                                            *monitor = Some(active_monitor);
                                            *status = "Проверка микрофона запущена".into();
                                        }
                                        Err(error) => *status = error,
                                    }
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Уровень");
                            ui.add(egui::ProgressBar::new(*level).desired_width(180.0).show_percentage());
                        });
                        ui.label("Тест выводит звук микрофона на устройство воспроизведения. Используйте наушники, чтобы избежать акустической обратной связи.");
                        ui.label(format!("Состояние приложения: {}", voice_status));
                        if *system_ready { ui.colored_label(egui::Color32::GREEN, "Система распознавания готова к удержанию кнопки."); }
                        ui.separator();
                        ui.label("Запись запускается удержанием назначенной кнопки; распознавание — при отпускании.");
                        ui.separator();
                        ui.heading("Словарь точных фраз");
                        ui.label("Укажите вариант, который выдаёт Whisper, и правильную фразу. Совпадение только по всей фразе; остальной текст не меняется.");
                        let mut remove_index = None;
                        for (index, correction) in settings.phrase_corrections.iter_mut().enumerate() {
                            ui.group(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label("Whisper распознал:");
                                    ui.text_edit_singleline(&mut correction.recognized);
                                });
                                ui.horizontal(|ui| {
                                    ui.label("Заменить на:");
                                    ui.text_edit_singleline(&mut correction.replacement);
                                    if ui.button("Удалить").clicked() { remove_index = Some(index); }
                                });
                            });
                        }
                        if let Some(index) = remove_index { settings.phrase_corrections.remove(index); }
                        if ui.button("Добавить правило").clicked() {
                            settings.phrase_corrections.push(PhraseCorrection { recognized: String::new(), replacement: String::new() });
                        }
                        if let Err(error) = validate_corrections(&settings.phrase_corrections) {
                            ui.colored_label(egui::Color32::YELLOW, error);
                        }
                        });
                    });
                    if ctx.input(|i| i.viewport().close_requested()) {
                        *show_settings = false;
                        *capture = None;
                        *monitor = None;
                        *level = 0.0;
                    }
                },
            );
        }
        let apps_state = viewport_settings.clone();
        if self.show_apps {
            ctx.show_viewport_deferred(
                egui::ViewportId::from_hash_of("textvoice-applications"),
                egui::ViewportBuilder::default()
                    .with_title("TextVoice — Приложения")
                    .with_inner_size([560.0, 430.0]),
                move |ctx, _class| {
                    let mut state = apps_state.lock().unwrap();
                    let (settings, windows, _, _, show_apps, _, _, _, _, _, _) = &mut *state;
                    if !*show_apps {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        return;
                    }
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.heading("Разрешённые приложения");
                            if ui.button("Обновить список").clicked() {
                                #[cfg(windows)]
                                {
                                    *windows = win::list_windows();
                                }
                                #[cfg(not(windows))]
                                {
                                    windows.clear();
                                }
                            }
                        });
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            if windows.is_empty() {
                                ui.label("Нажмите «Обновить список» для поиска окон.");
                            }
                            let mut apps = BTreeMap::<String, (String, String)>::new();
                            for item in windows.iter() {
                                apps.entry(item.process.to_lowercase())
                                    .or_insert_with(|| (item.process.clone(), item.title.clone()));
                            }
                            for (key, (process_name, title)) in apps {
                                let rule = settings.rules.entry(key.clone()).or_default();
                                egui::CollapsingHeader::new(format!("{title}  ·  {process_name}"))
                                    .id_salt(("app-rule", &key))
                                    .show(ui, |ui| {
                                        ui.checkbox(
                                            &mut rule.enabled,
                                            "Разрешить отправку в это приложение",
                                        );
                                        ui.checkbox(&mut rule.auto_open_chat, "Автооткрытие чата");
                                        if rule.auto_open_chat {
                                            ui.horizontal(|ui| {
                                                ui.label("Клавиша чата:");
                                                ui.text_edit_singleline(&mut rule.focus_key);
                                            });
                                        }
                                        ui.checkbox(
                                            &mut rule.auto_send_enter,
                                            "Автоотправка Enter",
                                        );
                                        ui.horizontal(|ui| {
                                            ui.label("Метод ввода:");
                                            egui::ComboBox::from_id_salt(("input-method", &key))
                                                .selected_text(rule.input_method.label())
                                                .show_ui(ui, |ui| {
                                                    for method in [
                                                        InputMethod::SendInputUnicode,
                                                        InputMethod::PostMessageChar,
                                                        InputMethod::Clipboard,
                                                        InputMethod::Auto,
                                                    ] {
                                                        ui.selectable_value(
                                                            &mut rule.input_method,
                                                            method,
                                                            method.label(),
                                                        );
                                                    }
                                                });
                                        });
                                    });
                            }
                        });
                        ui.label(
                            "Назначенные кнопки перехватываются только в разрешённых приложениях.",
                        );
                    });
                    if ctx.input(|i| i.viewport().close_requested()) {
                        *show_apps = false;
                    }
                },
            );
        }
        if let Ok(mut state) = viewport_settings.lock() {
            self.settings = state.0.clone();
            self.windows = state.1.clone();
            self.capture_binding = state.2;
            self.show_settings = state.3;
            self.show_apps = state.4;
        }
    }
}

impl TextVoiceApp {
    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new("Настройки TextVoice").open(&mut open).default_width(360.0).show(ctx, |ui| {
            ui.heading("Назначение кнопок мыши");
            ui.label("Нажмите «Назначить», затем нужную кнопку мыши.");
            ui.horizontal(|ui| {
                ui.label(format!("Отправить: {}", binding_label(&self.settings.send_button)));
                let waiting = self.capture_binding == Some(BindingTarget::Send);
                if ui.button(if waiting { "Ожидание…" } else { "Назначить" }).clicked() { self.capture_binding = Some(BindingTarget::Send); }
            });
            ui.horizontal(|ui| {
                ui.label(format!("Запись: {}", binding_label(&self.settings.capture_button)));
                let waiting = self.capture_binding == Some(BindingTarget::Capture);
                if ui.button(if waiting { "Ожидание…" } else { "Назначить" }).clicked() { self.capture_binding = Some(BindingTarget::Capture); }
            });
            if self.capture_binding.is_some() && ui.button("Отменить назначение").clicked() { self.capture_binding = None; }
            if self.capture_binding.is_some() { ui.colored_label(egui::Color32::YELLOW, "Нажмите кнопку мыши для назначения. Текущие действия временно приостановлены."); }
            ui.separator();
            ui.label("Удерживайте кнопку записи, говорите и отпустите — готовая фраза появится в панели.");
        });
        if self.show_settings && !open {
            self.capture_binding = None;
        }
        self.show_settings = open;
    }

    fn apps_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_apps;
        egui::Window::new("Разрешённые приложения").open(&mut open).default_width(520.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Выбор приложений");
                if ui.button("Обновить список").clicked() {
                    #[cfg(windows)] { self.windows = win::list_windows(); self.status = format!("Найдено окон: {}", self.windows.len()); }
                    #[cfg(not(windows))] { self.status = "Перечисление окон поддерживается только на Windows".into(); }
                }
            });
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                if self.windows.is_empty() { ui.label("Нажмите «Обновить список» для поиска окон."); }
                for item in &self.windows {
                    let key = item.process.to_lowercase();
                    let rule = self.settings.rules.entry(key.clone()).or_default();
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut rule.enabled, "");
                        let label = format!("{}  [{}]", item.title, item.process);
                        if ui.selectable_label(self.settings.selected_process.as_deref() == Some(&key), label).clicked() { self.settings.selected_process = Some(key.clone()); }
                    });
                }
            });
            if let Some(process) = self.settings.selected_process.clone() {
                if let Some(rule) = self.settings.rules.get_mut(&process) {
                    ui.separator();
                    ui.label(format!("Правило: {process}"));
                    ui.checkbox(&mut rule.auto_open_chat, "Нажать клавишу открытия чата, затем отправить");
                    if rule.auto_open_chat {
                        ui.horizontal(|ui| { ui.label("Клавиша открытия чата:"); ui.text_edit_singleline(&mut rule.focus_key); });
                        ui.label("После вставки программа нажмёт Enter для отправки.");
                    } else { ui.label("Текст вставляется в уже активное поле; Enter не нажимается."); }
                    ui.horizontal(|ui| {
                        ui.label("Метод ввода:");
                        egui::ComboBox::from_id_salt(("selected-input-method", &process))
                            .selected_text(rule.input_method.label())
                            .show_ui(ui, |ui| {
                                for method in [
                                    InputMethod::SendInputUnicode,
                                    InputMethod::PostMessageChar,
                                    InputMethod::Clipboard,
                                    InputMethod::Auto,
                                ] {
                                    ui.selectable_value(
                                        &mut rule.input_method,
                                        method,
                                        method.label(),
                                    );
                                }
                            });
                    });
                    if rule.input_method == InputMethod::Auto {
                        ui.small("Пробует следующий метод только если предыдущий завершился ошибкой WinAPI.");
                    }
                }
            }
            ui.label("Mouse4: удерживать для записи, отпустить для распознавания. Mouse5: отправить последнюю фразу.");
        });
        self.show_apps = open;
    }

    fn remember_correction(&mut self) {
        let Some(raw) = self.raw_phrase.as_deref() else {
            return;
        };
        let source = normalize_phrase(raw);
        let target = self.latest_phrase.trim().to_owned();
        if source.is_empty() || normalize_phrase(&target).is_empty() {
            self.status = "Нельзя запомнить пустую фразу".into();
            return;
        }
        if source == normalize_phrase(&target) {
            self.status = "Текст не изменён — исправление не добавлено".into();
            self.correction_pending = false;
            return;
        }
        if let Some(existing) = self
            .settings
            .phrase_corrections
            .iter_mut()
            .find(|r| normalize_phrase(&r.recognized) == source)
        {
            existing.replacement = target;
        } else {
            self.settings.phrase_corrections.push(PhraseCorrection {
                recognized: raw.to_owned(),
                replacement: target,
            });
        }
        self.correction_pending = false;
        self.status =
            "Пара фраз сохранена локально и будет применяться при точном совпадении".into();
    }

    fn start_voice_system(&mut self) {
        let model_path = whisper_model_path();
        if !model_path.is_file() {
            self.status = format!("Модель Whisper Small не найдена: {}", model_path.display());
            return;
        }
        match recognition::Recognition::start(model_path) {
            Ok(recognition) => {
                self.recognition = Some(recognition);
                self.system_ready = true;
                self.voice_status = "Whisper готов. Удерживайте кнопку записи".into();
                self.status = "Система готова к push-to-talk".into();
            }
            Err(error) => {
                self.voice_status = "Ошибка Whisper".into();
                self.status = error;
            }
        }
    }

    fn stop_voice_system(&mut self) {
        self.active_capture = None;
        self.recognition = None;
        self.system_ready = false;
        self.voice_running = false;
        self.voice_status = "Остановлено".into();
        self.status = "Система распознавания остановлена".into();
    }

    fn start_push_to_talk(&mut self) {
        if self.active_capture.is_some() || !self.system_ready {
            return;
        }
        self.latest_phrase.clear();
        self.raw_phrase = None;
        self.correction_pending = false;
        let Some(recognition) = self.recognition.as_ref() else {
            return;
        };
        if let Err(error) = recognition.begin() {
            self.status = error;
            return;
        }
        match audio::start_capture(
            self.settings.selected_microphone.as_deref(),
            recognition.audio_sender(),
            recognition.dropped_audio_counter(),
        ) {
            Ok(capture) => {
                self.active_capture = Some(capture);
                self.voice_running = true;
                self.voice_status = "Запись… отпустите кнопку для распознавания".into();
            }
            Err(error) => {
                let _ = recognition.end();
                self.status = error;
            }
        }
    }

    fn finish_push_to_talk(&mut self) {
        if self.active_capture.take().is_some() {
            self.voice_running = false;
            if let Some(recognition) = &self.recognition {
                let _ = recognition.end();
            }
            self.voice_status = "Распознавание записи…".into();
        }
    }

    fn send_current_phrase(&mut self) {
        let status = send_current(&self.settings, &self.latest_phrase);
        if status.starts_with("Текст передан") {
            self.latest_phrase.clear();
        }
        self.status = status;
    }

    fn apply_captured_binding(&mut self, code: u16) {
        let Some(target) = self.capture_binding.take() else {
            return;
        };
        let new_value = match code {
            1 => "LEFT",
            2 => "RIGHT",
            3 => "MIDDLE",
            4 => "XBUTTON1",
            5 => "XBUTTON2",
            _ => return,
        };
        match target {
            BindingTarget::Send => {
                if binding_code(&self.settings.capture_button) == Some(code) {
                    self.settings.capture_button.clear();
                }
                self.settings.send_button = new_value.into();
            }
            BindingTarget::Capture => {
                if binding_code(&self.settings.send_button) == Some(code) {
                    self.settings.send_button.clear();
                }
                self.settings.capture_button = new_value.into();
            }
        }
        self.status = format!(
            "Назначена кнопка {new_value}; прежнее назначение освобождено, если оно было занято"
        );
    }
}

fn apply_app_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = egui::Color32::from_rgb(18, 22, 32);
    visuals.panel_fill = egui::Color32::from_rgb(18, 22, 32);
    visuals.extreme_bg_color = egui::Color32::from_rgb(11, 14, 22);
    visuals.faint_bg_color = egui::Color32::from_rgb(27, 33, 47);
    visuals.selection.bg_fill = egui::Color32::from_rgb(51, 105, 179);
    visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(25, 31, 44);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(35, 44, 61);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(48, 62, 84);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(44, 112, 196);
    visuals.widgets.open.bg_fill = egui::Color32::from_rgb(35, 44, 61);
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.visuals.window_corner_radius = egui::CornerRadius::same(10);
        style.visuals.menu_corner_radius = egui::CornerRadius::same(8);
    });
}

fn normalize_phrase(value: &str) -> String {
    value
        .trim()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(|c: char| c.is_ascii_punctuation() || "«»“”„‟…。！？؟،؛".contains(c))
        .to_lowercase()
}

fn validate_corrections(corrections: &[PhraseCorrection]) -> Result<(), &'static str> {
    let mut variants = std::collections::HashSet::new();
    for correction in corrections {
        let source = normalize_phrase(&correction.recognized);
        let target = normalize_phrase(&correction.replacement);
        if source.is_empty() || target.is_empty() {
            return Err("Заполните оба поля или удалите пустое правило.");
        }
        if !variants.insert(source) {
            return Err(
                "Варианты распознавания должны быть уникальными; правило не сохранено для коррекции.",
            );
        }
    }
    Ok(())
}

fn correct_phrase(
    phrase: &str,
    corrections: &[PhraseCorrection],
) -> Result<Option<String>, String> {
    validate_corrections(corrections).map_err(str::to_owned)?;
    let normalized = normalize_phrase(phrase);
    Ok(corrections
        .iter()
        .find(|rule| normalize_phrase(&rule.recognized) == normalized)
        .map(|rule| rule.replacement.trim().to_owned()))
}

fn binding_code(binding: &str) -> Option<u16> {
    match binding.to_ascii_uppercase().as_str() {
        "LEFT" => Some(1),
        "RIGHT" => Some(2),
        "MIDDLE" => Some(3),
        "XBUTTON1" => Some(4),
        "XBUTTON2" => Some(5),
        _ => None,
    }
}
fn binding_label(binding: &str) -> &str {
    match binding.to_ascii_uppercase().as_str() {
        "LEFT" => "Левая кнопка",
        "RIGHT" => "Правая кнопка",
        "MIDDLE" => "Средняя кнопка",
        "XBUTTON1" => "Mouse 4",
        "XBUTTON2" => "Mouse 5",
        _ => "Не назначено",
    }
}

fn send_current(settings: &Settings, phrase: &str) -> String {
    if phrase.trim().is_empty() {
        return "Нет распознанного текста для отправки".into();
    }
    #[cfg(windows)]
    {
        match win::send_to_foreground(settings, phrase) {
            Ok(()) => "Текст передан активному разрешённому приложению".into(),
            Err(error) => error,
        }
    }
    #[cfg(not(windows))]
    {
        "Передача текста поддерживается только на Windows".into()
    }
}

fn whisper_model_path() -> std::path::PathBuf {
    const WHISPER_MODEL_FILE: &str = "ggml-small-q5_1.bin";

    let executable_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    // Search beside the executable and in its parent directories. This supports
    // both a portable folder and the repository's target/release layout.
    let mut directory = Some(executable_dir.as_path());
    while let Some(current) = directory {
        let candidate = current.join("models").join(WHISPER_MODEL_FILE);
        if candidate.is_file() {
            return candidate;
        }
        directory = current.parent();
    }

    executable_dir.join("models").join(WHISPER_MODEL_FILE)
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TextVoice")
            .with_inner_size([430.0, 300.0])
            .with_always_on_top()
            .with_min_inner_size([360.0, 240.0]),
        ..Default::default()
    };
    eframe::run_native(
        "TextVoice",
        options,
        Box::new(|cc| {
            let app: TextVoiceApp = cc
                .storage
                .and_then(|s| eframe::get_value(s, eframe::APP_KEY))
                .unwrap_or_default();
            Ok(Box::new(app))
        }),
    )
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedApp {
    Current((Settings, String, bool, bool)),
    Legacy((Settings, String, bool)),
}

impl Serialize for TextVoiceApp {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (
            &self.settings,
            &self.latest_phrase,
            self.show_settings,
            self.show_apps,
        )
            .serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for TextVoiceApp {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (settings, latest_phrase, show_settings, show_apps) =
            match SavedApp::deserialize(deserializer)? {
                SavedApp::Current((s, p, settings_open, apps_open)) => {
                    (s, p, settings_open, apps_open)
                }
                SavedApp::Legacy((s, p, settings_open)) => (s, p, settings_open, false),
            };
        #[cfg(windows)]
        let (mouse_hook, hook_events) = mouse_hook::MouseHook::start()
            .map(|(h, e)| (Some(h), Some(e)))
            .unwrap_or((None, None));
        let viewport_state = std::sync::Arc::new(std::sync::Mutex::new((
            settings.clone(),
            Vec::new(),
            None,
            show_settings,
            show_apps,
            Vec::new(),
            "Остановлено".into(),
            false,
            0.0,
            String::new(),
            None,
        )));
        Ok(Self {
            settings,
            windows: Vec::new(),
            latest_phrase,
            raw_phrase: None,
            correction_pending: false,
            status: "Запустите обновление списка приложений".into(),
            show_settings,
            show_apps,
            capture_binding: None,
            viewport_state,
            microphone_devices: audio::input_devices()
                .map(|d| d.into_iter().map(|d| d.name).collect())
                .unwrap_or_default(),
            voice_running: false,
            system_ready: false,
            active_capture: None,
            recognition: None,
            microphone_level: 0.0,
            voice_status: "Остановлено".into(),
            #[cfg(windows)]
            mouse_hook,
            #[cfg(windows)]
            hook_events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_app_rule_migrates_open_chat_and_defaults_enter_on() {
        let legacy: AppRule = serde_json::from_str(
            r#"{"enabled":true,"open_chat_before_send":true,"focus_key":"T"}"#,
        )
        .unwrap();
        assert!(legacy.enabled);
        assert!(legacy.auto_open_chat);
        assert!(legacy.auto_send_enter);
        assert_eq!(legacy.focus_key, "T");
    }

    #[test]
    fn app_rule_stores_open_chat_and_enter_independently() {
        let rule = AppRule {
            enabled: true,
            auto_open_chat: true,
            auto_send_enter: false,
            focus_key: "T".into(),
            input_method: InputMethod::Clipboard,
        };
        let decoded: AppRule =
            serde_json::from_str(&serde_json::to_string(&rule).unwrap()).unwrap();
        assert!(decoded.auto_open_chat);
        assert!(!decoded.auto_send_enter);
        assert_eq!(decoded.input_method, InputMethod::Clipboard);
    }

    #[test]
    fn legacy_app_rule_defaults_to_sendinput_unicode() {
        let legacy: AppRule = serde_json::from_str(
            r#"{"enabled":true,"auto_open_chat":false,"auto_send_enter":true,"focus_key":"T"}"#,
        )
        .unwrap();
        assert_eq!(legacy.input_method, InputMethod::SendInputUnicode);
    }

    #[test]
    fn defaults_keep_existing_side_button_bindings() {
        let settings = Settings::default();
        assert_eq!(binding_code(&settings.capture_button), Some(4));
        assert_eq!(binding_code(&settings.send_button), Some(5));
    }

    #[test]
    fn applies_only_exact_phrase_corrections() {
        let rules = vec![PhraseCorrection {
            recognized: "проверка програмы раз два три".into(),
            replacement: "Проверка программы раз два три".into(),
        }];
        assert_eq!(
            correct_phrase(" Проверка програмы раз два три! ", &rules).unwrap(),
            Some("Проверка программы раз два три".into())
        );
        assert_eq!(
            correct_phrase("Это проверка програмы раз два три", &rules).unwrap(),
            None
        );
        assert_eq!(correct_phrase("Совсем другая фраза", &rules).unwrap(), None);
    }

    #[test]
    fn rejects_duplicate_aliases_and_empty_rules() {
        let duplicate = vec![
            PhraseCorrection {
                recognized: "тест".into(),
                replacement: "первый".into(),
            },
            PhraseCorrection {
                recognized: " ТЕСТ! ".into(),
                replacement: "второй".into(),
            },
        ];
        assert!(validate_corrections(&duplicate).is_err());
        assert!(
            validate_corrections(&[PhraseCorrection {
                recognized: String::new(),
                replacement: "слово".into()
            }])
            .is_err()
        );
    }

    #[test]
    fn dictionary_settings_round_trip_and_default_empty() {
        let settings = Settings::default();
        assert!(settings.phrase_corrections.is_empty());
        let rule = PhraseCorrection {
            recognized: "тест ошибка".into(),
            replacement: "тест исправлен".into(),
        };
        let encoded = serde_json::to_string(&rule).unwrap();
        let decoded: PhraseCorrection = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, rule);
    }
}
