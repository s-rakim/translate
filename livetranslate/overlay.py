"""The translucent, always-on-top overlay window."""

from __future__ import annotations

from PySide6.QtCore import QPoint, QRectF, Qt, Signal
from PySide6.QtGui import QAction, QActionGroup, QColor, QFontMetrics, QGuiApplication, QPainter, QPen
from PySide6.QtWidgets import (QComboBox, QFrame, QHBoxLayout, QLabel, QMenu, QPushButton,
                               QSizeGrip, QSizePolicy, QVBoxLayout, QWidget)

from .config import Config
from .languages import AUTO, LANGUAGES

STYLE = """
QWidget { font-family: 'Segoe UI'; color: #e2e8f0; }
QComboBox { background: rgba(255,255,255,18); border: 1px solid rgba(255,255,255,32);
            border-radius: 7px; padding: 3px 8px; font-size: 12px; min-width: 118px; }
QComboBox:hover { border-color: rgba(56,189,248,170); }
QComboBox::drop-down { border: none; width: 14px; }
QComboBox QAbstractItemView { background: #1b1f2a; border: 1px solid #334155; color: #e2e8f0;
                              selection-background-color: #0284c7; outline: 0; }
QPushButton { background: rgba(255,255,255,18); border: 1px solid rgba(255,255,255,32);
              border-radius: 7px; padding: 3px 9px; font-size: 12px; }
QPushButton:hover { background: rgba(255,255,255,40); }
QPushButton::menu-indicator { image: none; width: 0; }
QPushButton#toggle { font-weight: 600; min-width: 42px; color: #94a3b8; }
QPushButton#toggle[on="true"] { background: #16a34a; border-color: #4ade80; color: white; }
QPushButton#flat { background: transparent; border: none; padding: 2px 6px; color: #94a3b8; font-size: 13px; }
QPushButton#flat:hover { color: #f8fafc; background: rgba(255,255,255,25); }
QLabel#source { font-size: 15px; color: #f8fafc; }
QLabel#target { font-size: 15px; color: #7dd3fc; }
QLabel#source[empty="true"], QLabel#target[empty="true"] { color: #64748b; font-size: 13px; }
QLabel#meta { font-size: 11px; color: #94a3b8; }
QLabel#error { font-size: 11px; color: #fca5a5; }
QFrame#rule { background: rgba(255,255,255,28); border: none; }
QMenu { background: #1b1f2a; border: 1px solid #334155; padding: 4px; color: #e2e8f0; }
QMenu::item { padding: 5px 22px 5px 22px; border-radius: 5px; }
QMenu::item:selected { background: #0284c7; }
QMenu::separator { height: 1px; background: #334155; margin: 4px 6px; }
"""

PLACEHOLDER_OFF = "Translation is off. Click ON or press Ctrl+Alt+T, then type."
PLACEHOLDER_ON = "Start typing. Enter = new line · Esc = finish · Ctrl+Alt+T = off"
PLACEHOLDER_TARGET = "The translation shows here and is typed into the app you clicked last."
OPACITIES = (0.6, 0.75, 0.92, 1.0)


class Overlay(QWidget):
    toggle_clicked = Signal()
    languages_changed = Signal(str, str)
    swap_clicked = Signal()
    backend_chosen = Signal(str)
    deepl_key_clicked = Signal()
    split_sentences_toggled = Signal(bool)
    opacity_chosen = Signal(float)
    quit_clicked = Signal()
    geometry_changed = Signal()

    def __init__(self, cfg: Config):
        super().__init__(None, Qt.WindowType.FramelessWindowHint | Qt.WindowType.WindowStaysOnTopHint
                         | Qt.WindowType.Tool | Qt.WindowType.WindowDoesNotAcceptFocus)
        self.setAttribute(Qt.WidgetAttribute.WA_TranslucentBackground)
        self.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating)
        self.setWindowTitle("Live Translate")
        self.setStyleSheet(STYLE)
        self.setMinimumSize(400, 150)
        self.setWindowOpacity(cfg.opacity)
        self._active = False
        self._drag_from: QPoint | None = None
        self._target_title = ""
        self._detected = ""
        self._build(cfg)
        self.resize(cfg.width, cfg.height)
        self._place(cfg)

    # ---- construction ------------------------------------------------

    def _build(self, cfg: Config) -> None:
        root = QVBoxLayout(self)
        root.setContentsMargins(14, 10, 10, 6)
        root.setSpacing(6)

        header = QHBoxLayout()
        header.setSpacing(6)
        self.src_combo = self._combo([(AUTO, "Detect language")] + LANGUAGES, cfg.source_lang)
        self.swap_btn = self._button("⇄", tip="Swap languages")
        self.tgt_combo = self._combo(LANGUAGES, cfg.target_lang)
        self.toggle_btn = self._button("OFF", name="toggle", tip="Live translation on/off (Ctrl+Alt+T)")
        self.menu_btn = self._button("⋯", name="flat", tip="Settings")
        self.hide_btn = self._button("–", name="flat", tip="Hide (click the tray icon to show it again)")
        self.close_btn = self._button("✕", name="flat", tip="Quit Live Translate")
        for w in (self.src_combo, self.swap_btn, self.tgt_combo):
            header.addWidget(w)
        header.addStretch(1)
        for w in (self.toggle_btn, self.menu_btn, self.hide_btn, self.close_btn):
            header.addWidget(w)

        self.source_label = self._text_label("source")
        rule = QFrame()
        rule.setObjectName("rule")
        rule.setFixedHeight(1)
        self.target_label = self._text_label("target")

        footer = QHBoxLayout()
        footer.setSpacing(8)
        self.info_label = QLabel()
        self.info_label.setObjectName("meta")
        self.info_label.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Preferred)
        self.error_label = QLabel()
        self.error_label.setObjectName("error")
        self.error_label.hide()
        self.latency_label = QLabel()
        self.latency_label.setObjectName("meta")
        self.latency_label.setToolTip("Time the last translation took")
        grip = QSizeGrip(self)
        grip.setFixedSize(12, 12)
        footer.addWidget(self.info_label, 1)
        footer.addWidget(self.error_label)
        footer.addWidget(self.latency_label)
        footer.addWidget(grip, 0, Qt.AlignmentFlag.AlignBottom | Qt.AlignmentFlag.AlignRight)

        root.addLayout(header)
        root.addWidget(self.source_label, 1)
        root.addWidget(rule)
        root.addWidget(self.target_label, 1)
        root.addLayout(footer)

        self.src_combo.currentIndexChanged.connect(self._emit_languages)
        self.tgt_combo.currentIndexChanged.connect(self._emit_languages)
        self.swap_btn.clicked.connect(self.swap_clicked)
        self.toggle_btn.clicked.connect(self.toggle_clicked)
        self.hide_btn.clicked.connect(self.hide)
        self.close_btn.clicked.connect(self.quit_clicked)
        self.menu_btn.setMenu(self._settings_menu(cfg))

        self.set_text("", "", False)
        self.set_target("")

    def _combo(self, items, current: str) -> QComboBox:
        combo = QComboBox()
        combo.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        combo.setMaxVisibleItems(20)
        for code, name in items:
            combo.addItem(name, code)
        index = combo.findData(current)
        combo.setCurrentIndex(max(index, 0))
        return combo

    def _button(self, text: str, name: str = "", tip: str = "") -> QPushButton:
        btn = QPushButton(text)
        btn.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        btn.setCursor(Qt.CursorShape.PointingHandCursor)
        if name:
            btn.setObjectName(name)
        if tip:
            btn.setToolTip(tip)
        return btn

    def _text_label(self, name: str) -> QLabel:
        label = QLabel()
        label.setObjectName(name)
        label.setWordWrap(True)
        label.setTextFormat(Qt.TextFormat.PlainText)
        label.setAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignBottom)
        label.setSizePolicy(QSizePolicy.Policy.Ignored, QSizePolicy.Policy.Ignored)
        label.setMinimumHeight(22)
        return label

    def _settings_menu(self, cfg: Config) -> QMenu:
        menu = QMenu(self)
        service = menu.addMenu("Translation service")
        self._backend_group = QActionGroup(self)
        for code, label in (("google", "Google (free, fastest)"), ("deepl", "DeepL (needs an API key)")):
            action = QAction(label, self, checkable=True)
            action.setData(code)
            action.setChecked(cfg.backend == code)
            self._backend_group.addAction(action)
            service.addAction(action)
        self._backend_group.triggered.connect(lambda a: self.backend_chosen.emit(a.data()))

        key_action = QAction("Set DeepL API key…", self)
        key_action.triggered.connect(self.deepl_key_clicked)
        menu.addAction(key_action)

        split = QAction("Split at sentence ends", self, checkable=True)
        split.setChecked(cfg.split_sentences)
        split.setToolTip("Finished sentences are locked in, so less text gets retyped")
        split.toggled.connect(self.split_sentences_toggled)
        menu.addAction(split)

        opacity = menu.addMenu("Opacity")
        group = QActionGroup(self)
        for value in OPACITIES:
            action = QAction(f"{round(value * 100)}%", self, checkable=True)
            action.setData(value)
            action.setChecked(abs(cfg.opacity - value) < 0.01)
            group.addAction(action)
            opacity.addAction(action)
        group.triggered.connect(lambda a: self._apply_opacity(a.data()))

        menu.addSeparator()
        quit_action = QAction("Quit", self)
        quit_action.triggered.connect(self.quit_clicked)
        menu.addAction(quit_action)
        return menu

    def _apply_opacity(self, value: float) -> None:
        self.setWindowOpacity(value)
        self.opacity_chosen.emit(value)

    def _place(self, cfg: Config) -> None:
        if cfg.x is not None and cfg.y is not None:
            if QGuiApplication.screenAt(QPoint(cfg.x + 40, cfg.y + 20)) is not None:
                self.move(cfg.x, cfg.y)
                return
        screen = QGuiApplication.primaryScreen().availableGeometry()
        self.move(screen.center().x() - self.width() // 2, screen.bottom() - self.height() - 40)

    # ---- state shown -------------------------------------------------

    def set_active(self, on: bool) -> None:
        self._active = on
        self.toggle_btn.setText("ON" if on else "OFF")
        self.toggle_btn.setProperty("on", on)
        self.toggle_btn.style().unpolish(self.toggle_btn)
        self.toggle_btn.style().polish(self.toggle_btn)
        self.update()

    def set_text(self, source: str, target: str, active: bool) -> None:
        if source:
            source += "▏" if active else ""
        self._set_label(self.source_label, source, PLACEHOLDER_ON if active else PLACEHOLDER_OFF)
        self._set_label(self.target_label, target, PLACEHOLDER_TARGET)

    @staticmethod
    def _set_label(label: QLabel, text: str, placeholder: str) -> None:
        empty = not text
        label.setText(placeholder if empty else text)
        if label.property("empty") != empty:
            label.setProperty("empty", empty)
            label.style().unpolish(label)
            label.style().polish(label)

    def set_target(self, title: str) -> None:
        self._target_title = title
        self._render_info()

    def set_detected(self, name: str) -> None:
        self._detected = name
        self._render_info()

    def _render_info(self) -> None:
        if self._target_title:
            text = f"Typing into: {self._target_title}"
        else:
            text = "Click into Word, Google Docs or any text box"
        if self._detected:
            text = f"Detected {self._detected} · {text}"
        self.info_label.setToolTip(text)
        width = max(self.info_label.width(), 120)
        self.info_label.setText(QFontMetrics(self.info_label.font()).elidedText(
            text, Qt.TextElideMode.ElideRight, width))

    def set_latency(self, ms: float) -> None:
        self.latency_label.setText(f"{ms:.0f} ms")

    def set_status(self, message: str, error: bool = True) -> None:
        self.error_label.setObjectName("error" if error else "meta")
        self.error_label.style().unpolish(self.error_label)
        self.error_label.style().polish(self.error_label)
        self.error_label.setText(message)
        self.error_label.setVisible(bool(message))

    def set_languages(self, source: str, target: str) -> None:
        for combo, code in ((self.src_combo, source), (self.tgt_combo, target)):
            combo.blockSignals(True)
            index = combo.findData(code)
            if index >= 0:
                combo.setCurrentIndex(index)
            combo.blockSignals(False)

    def languages(self) -> tuple[str, str]:
        return self.src_combo.currentData(), self.tgt_combo.currentData()

    def set_backend(self, code: str) -> None:
        for action in self._backend_group.actions():
            action.setChecked(action.data() == code)

    def _emit_languages(self) -> None:
        self.languages_changed.emit(*self.languages())

    # ---- painting and dragging -------------------------------------

    def paintEvent(self, event) -> None:  # noqa: N802 (Qt name)
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        rect = QRectF(self.rect()).adjusted(1, 1, -1, -1)
        painter.setBrush(QColor(15, 18, 26, 228))
        border = QColor(56, 189, 248, 170) if self._active else QColor(255, 255, 255, 40)
        painter.setPen(QPen(border, 1.2))
        painter.drawRoundedRect(rect, 14, 14)

    def mousePressEvent(self, event) -> None:  # noqa: N802
        if event.button() == Qt.MouseButton.LeftButton:
            self._drag_from = event.globalPosition().toPoint() - self.frameGeometry().topLeft()

    def mouseMoveEvent(self, event) -> None:  # noqa: N802
        if self._drag_from is not None:
            self.move(event.globalPosition().toPoint() - self._drag_from)

    def mouseReleaseEvent(self, event) -> None:  # noqa: N802
        if self._drag_from is not None:
            self._drag_from = None
            self.geometry_changed.emit()

    def resizeEvent(self, event) -> None:  # noqa: N802
        super().resizeEvent(event)
        self._render_info()
        self.geometry_changed.emit()
