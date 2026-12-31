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

bool MyImeInputContext::applyResponse(QObject *target, MyImeKeyResponse &resp) {
    const bool handled = resp.handled;
    const bool hasCommit = (resp.commit != nullptr);
    const bool hasPreedit = (resp.preedit != nullptr);

    if (!hasCommit && !hasPreedit) {
        my_ime_key_response_free(&resp);
        return handled;
    }

    const QString commitStr = hasCommit ? QString::fromUtf8(resp.commit) : QString();
    const bool hadPreedit = !current_preedit_.isEmpty();
    if (hasPreedit) {
        current_preedit_ = QString::fromUtf8(resp.preedit);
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

            if (!guard.isNull()) {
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
    if (client_ == nullptr || !queries.testFlag(Qt::ImCursorRectangle)) {
        return;
    }
    QObject *target = QGuiApplication::focusObject();
    if (target == nullptr) {
        target = focus_object_.data();
    }
    if (target == nullptr) {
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
    const uint32_t keysym = static_cast<uint32_t>(keyEvent->nativeVirtualKey());
    const uint32_t modifiers = mapModifiers(keyEvent->modifiers(), keyEvent->nativeModifiers());

    MyImeKeyResponse resp =
        my_ime_client_key_event(client_, keycode, keysym, modifiers, pressed);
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
