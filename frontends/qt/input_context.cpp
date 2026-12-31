#include "input_context.hpp"

#include <cstdint>

#include <QCoreApplication>
#include <QEvent>
#include <QGuiApplication>
#include <QInputMethodEvent>
#include <QInputMethodQueryEvent>
#include <QKeyEvent>
#include <QList>
#include <QRect>
#include <QTextCharFormat>
#include <QVariant>

namespace {

// XKB/X11 CapsLock modifier mask bit (LockMask = 1 << 1).
constexpr uint32_t kNativeCapsLockMask = 1u << 1;

uint32_t normalizeScanCode(quint32 nativeScanCode) {
    return (nativeScanCode >= 8u)
        ? static_cast<uint32_t>(nativeScanCode - 8u)
        : static_cast<uint32_t>(nativeScanCode);
}

uint32_t mapModifiers(Qt::KeyboardModifiers qtMods, quint32 nativeMods) {
    uint32_t mods = 0u;
    if (qtMods.testFlag(Qt::ShiftModifier)) {
        mods |= MY_IME_MOD_SHIFT;
    }
    if (qtMods.testFlag(Qt::ControlModifier)) {
        mods |= MY_IME_MOD_CTRL;
    }
    if (qtMods.testFlag(Qt::AltModifier)) {
        mods |= MY_IME_MOD_ALT;
    }
    if (qtMods.testFlag(Qt::MetaModifier)) {
        mods |= MY_IME_MOD_SUPER;
    }
    if ((nativeMods & kNativeCapsLockMask) != 0u) {
        mods |= MY_IME_MOD_CAPS_LOCK;
    }
    return mods;
}

// Fallback Qt::Key -> XKB keysym mapping when nativeVirtualKey() reports 0.
uint32_t fallbackKeysym(const QKeyEvent *keyEvent) {
    switch (keyEvent->key()) {
        case Qt::Key_Return:
        case Qt::Key_Enter:
            return 0xff0du; // XK_Return
        case Qt::Key_Backspace:
            return 0xff08u; // XK_BackSpace
        case Qt::Key_Tab:
            return 0xff09u; // XK_Tab
        case Qt::Key_Escape:
            return 0xff1bu; // XK_Escape
        case Qt::Key_Space:
            return 0x0020u; // XK_space
        case Qt::Key_Hangul:
            return 0xff31u; // XK_Hangul
        default:
            break;
    }

    const QString text = keyEvent->text();
    if (text.size() == 1) {
        const ushort ch = text.at(0).unicode();
        if (ch >= 0x20u && ch <= 0x7eu) {
            return static_cast<uint32_t>(ch);
        }
    }

    const int qtKey = keyEvent->key();
    if (qtKey >= Qt::Key_A && qtKey <= Qt::Key_Z) {
        const bool shift = keyEvent->modifiers().testFlag(Qt::ShiftModifier);
        return static_cast<uint32_t>(shift ? qtKey : (qtKey + ('a' - 'A')));
    }
    return 0u;
}

// Mirrors `frontend-wayland/src/repeat.rs::should_repeat_response` (inverted):
// toggle keys return handled=true with either preedit==NULL or (commit!=NULL && preedit=="").
bool isToggleResponse(const MyImeKeyResponse &resp) {
    if (!resp.handled) {
        return false;
    }
    if (resp.preedit == nullptr) {
        return true;
    }
    return (resp.preedit[0] == '\0') && (resp.commit != nullptr && resp.commit[0] != '\0');
}

QList<QInputMethodEvent::Attribute> buildPreeditAttrs(const QString &preedit) {
    QList<QInputMethodEvent::Attribute> attrs;
    if (!preedit.isEmpty()) {
        const int preeditLen = static_cast<int>(preedit.length());
        QTextCharFormat fmt;
        fmt.setUnderlineStyle(QTextCharFormat::SingleUnderline);
        attrs.append(QInputMethodEvent::Attribute(
            QInputMethodEvent::TextFormat,
            0,
            preeditLen,
            fmt
        ));
        attrs.append(QInputMethodEvent::Attribute(
            QInputMethodEvent::Cursor,
            preeditLen,
            1,
            QVariant()
        ));
    }
    return attrs;
}

bool objectAcceptsInputMethod(QObject *target, bool cachedAccepted) {
    if (target == nullptr) {
        return false;
    }
    QInputMethodQueryEvent query(Qt::ImEnabled | Qt::ImHints);
    QCoreApplication::sendEvent(target, &query);

    const auto hints = static_cast<Qt::InputMethodHints>(query.value(Qt::ImHints).toInt());
    if (hints.testFlag(Qt::ImhHiddenText)) {
        return false;
    }
    const QVariant enabled = query.value(Qt::ImEnabled);
    if (enabled.isValid()) {
        return enabled.toBool();
    }
    return cachedAccepted;
}

} // namespace

MyImeInputContext::MyImeInputContext()
    : client_(my_ime_client_new(MY_IME_PROTOCOL_QT)) {}

MyImeInputContext::~MyImeInputContext() {
    my_ime_client_free(client_);
    client_ = nullptr;
}

bool MyImeInputContext::isValid() const {
    return client_ != nullptr;
}

void MyImeInputContext::clearSuppressedToggleRepeat() {
    has_suppressed_toggle_repeat_ = false;
    suppressed_toggle_keycode_ = 0;
    suppressed_toggle_qt_key_ = 0;
}

bool MyImeInputContext::applyResponse(QObject *target, MyImeKeyResponse &resp) {
    const bool handled = resp.handled;
    const bool hasCommit = (resp.commit != nullptr);
    const bool hasPreedit = (resp.preedit != nullptr);

    if (!hasCommit && !hasPreedit) {
        my_ime_key_response_free(&resp);
        // Clear stale preedit ONLY on actual daemon disconnect (Fail-Open),
        // never on normal modifier-only bypasses (e.g. Shift for ㄲ).
        if (!current_preedit_.isEmpty() && !my_ime_client_is_connected(client_)) {
            current_preedit_.clear();
            if (target != nullptr) {
                QInputMethodEvent clearEvent;
                QCoreApplication::sendEvent(target, &clearEvent);
            }
        }
        return handled;
    }

    const QString commitStr = hasCommit ? QString::fromUtf8(resp.commit) : QString();
    const bool hadPreedit = !current_preedit_.isEmpty();
    if (hasPreedit) {
        current_preedit_ = QString::fromUtf8(resp.preedit);
    } else if (hasCommit) {
        // Defensive clear if a commit ever arrives without an explicit preedit field.
        current_preedit_.clear();
    }

    if (target != nullptr) {
        if (!commitStr.isEmpty() && !current_preedit_.isEmpty()) {
            // Work around KDE KTextEditor bug (KDE Bug 525233) where combining
            // commitString and a non-empty preeditString in a single event places
            // the new preedit before the committed character.
            QPointer<QObject> guard(target);
            QInputMethodEvent commitEvent;
            commitEvent.setCommitString(commitStr);
            QCoreApplication::sendEvent(guard.data(), &commitEvent);

            if (!guard.isNull() && !current_preedit_.isEmpty()) {
                QInputMethodEvent preeditEvent(
                    current_preedit_,
                    buildPreeditAttrs(current_preedit_)
                );
                QCoreApplication::sendEvent(guard.data(), &preeditEvent);
            }
        } else if (!commitStr.isEmpty()) {
            QInputMethodEvent commitEvent;
            commitEvent.setCommitString(commitStr);
            QCoreApplication::sendEvent(target, &commitEvent);
        } else if (!current_preedit_.isEmpty() || hadPreedit) {
            QInputMethodEvent preeditEvent(
                current_preedit_,
                buildPreeditAttrs(current_preedit_)
            );
            QCoreApplication::sendEvent(target, &preeditEvent);
        }
    }

    my_ime_key_response_free(&resp);
    return handled;
}

void MyImeInputContext::reset() {
    clearSuppressedToggleRepeat();
    if (client_ == nullptr) {
        return;
    }
    QObject *target = focus_object_.data();
    if (target == nullptr) {
        target = QGuiApplication::focusObject();
    }
    MyImeKeyResponse resp = my_ime_client_reset(client_);
    (void)applyResponse(target, resp);
}

void MyImeInputContext::commit() {
    reset();
}

void MyImeInputContext::update(Qt::InputMethodQueries queries) {
    if (client_ == nullptr) {
        return;
    }
    QObject *target = QGuiApplication::focusObject();
    if (target == nullptr) {
        target = focus_object_.data();
    }
    if (target == nullptr) {
        return;
    }

    if ((queries.testFlag(Qt::ImEnabled) || queries.testFlag(Qt::ImHints)) && has_focus_object_) {
        if (!objectAcceptsInputMethod(target, inputMethodAccepted())) {
            setFocusObject(nullptr);
            return;
        }
    }

    if (!queries.testFlag(Qt::ImCursorRectangle)) {
        return;
    }

    QInputMethodQueryEvent query(Qt::ImCursorRectangle);
    QCoreApplication::sendEvent(target, &query);
    const QRect rect = query.value(Qt::ImCursorRectangle).toRect();
    if (rect.isValid()) {
        my_ime_client_set_cursor_rect(
            client_,
            static_cast<int32_t>(rect.x()),
            static_cast<int32_t>(rect.y()),
            static_cast<int32_t>(rect.width()),
            static_cast<int32_t>(rect.height())
        );
    }
}

bool MyImeInputContext::filterEvent(const QEvent *event) {
    if (event == nullptr || client_ == nullptr) {
        return false;
    }

    const QEvent::Type etype = event->type();
    if (etype != QEvent::KeyPress && etype != QEvent::KeyRelease) {
        return false;
    }

    // Query live focusObject() so popup-embedded inputs (e.g. QLineEdit inside
    // QMenu in Konsole) work even when Qt does not invoke setFocusObject().
    QObject *target = QGuiApplication::focusObject();
    if (target == nullptr) {
        target = focus_object_.data();
    }
    if (target == nullptr) {
        return false;
    }

    QPointer<QObject> targetGuard(target);
    if (!objectAcceptsInputMethod(targetGuard.data(), inputMethodAccepted())) {
        if (has_focus_object_) {
            setFocusObject(nullptr);
        }
        return false;
    }

    if (!has_focus_object_ || target != focus_object_.data()) {
        setFocusObject(targetGuard.data());
        if (targetGuard.isNull()) {
            return false;
        }
    }

    const auto *keyEvent = static_cast<const QKeyEvent *>(event);
    const bool pressed = (etype == QEvent::KeyPress);
    const uint32_t keycode = normalizeScanCode(keyEvent->nativeScanCode());
    uint32_t keysym = static_cast<uint32_t>(keyEvent->nativeVirtualKey());
    if (keysym == 0u) {
        keysym = fallbackKeysym(keyEvent);
    }
    const uint32_t modifiers = mapModifiers(keyEvent->modifiers(), keyEvent->nativeModifiers());

    // Suppress OS auto-repeat ONLY for the key that just triggered a Hangul/Latin
    // toggle (preventing Shift+Space oscillation). Never suppress BackSpace or
    // normal typing/navigation repeats. Match both keycode and Qt::Key so synthetic
    // events with nativeScanCode() == 0 cannot collide.
    const int qtKey = keyEvent->key();
    if (!pressed) {
        clearSuppressedToggleRepeat();
    } else if (keyEvent->isAutoRepeat()) {
        const bool sameSuppressedKey = has_suppressed_toggle_repeat_
            && keycode == suppressed_toggle_keycode_ && qtKey == suppressed_toggle_qt_key_;
        if (qtKey != Qt::Key_Backspace && sameSuppressedKey) {
            return true;
        }
        if (has_suppressed_toggle_repeat_ && !sameSuppressedKey) {
            clearSuppressedToggleRepeat();
        }
    } else {
        clearSuppressedToggleRepeat();
    }

    MyImeKeyResponse resp =
        my_ime_client_key_event(client_, keycode, keysym, modifiers, pressed);
    const bool shouldSuppressRepeat =
        pressed && !keyEvent->isAutoRepeat() && qtKey != Qt::Key_Backspace
        && isToggleResponse(resp);
    if (shouldSuppressRepeat) {
        has_suppressed_toggle_repeat_ = true;
        suppressed_toggle_keycode_ = keycode;
        suppressed_toggle_qt_key_ = qtKey;
    }
    return applyResponse(targetGuard.data(), resp);
}

void MyImeInputContext::setFocusObject(QObject *object) {
    const bool accepts =
        (object != nullptr) && objectAcceptsInputMethod(object, inputMethodAccepted());
    QObject *nextTarget = accepts ? object : nullptr;

    if (has_focus_object_ && !focus_object_.isNull() && focus_object_.data() == nextTarget) {
        return;
    }
    if (!has_focus_object_ && nextTarget == nullptr) {
        return;
    }

    clearSuppressedToggleRepeat();

    if (has_focus_object_ && client_ != nullptr) {
        MyImeKeyResponse resp = my_ime_client_focus_out(client_);
        if (!focus_object_.isNull()) {
            (void)applyResponse(focus_object_.data(), resp);
        } else {
            // Previous widget was destroyed before setFocusObject(); still drop
            // daemon preedit so it cannot leak into the next focused widget.
            my_ime_key_response_free(&resp);
            current_preedit_.clear();
        }
        has_focus_object_ = false;
    } else {
        current_preedit_.clear();
    }

    focus_object_ = nextTarget;

    if (!focus_object_.isNull() && client_ != nullptr) {
        has_focus_object_ = true;
        my_ime_client_focus_in(client_);
    }
}
