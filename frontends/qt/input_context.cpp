#include "input_context.hpp"

#include <cstdint>

#include <QCoreApplication>
#include <QEvent>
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

    // Avoid sending an empty no-op QInputMethodEvent when nothing changed visually.
    const bool shouldSend = !commitStr.isEmpty() || !current_preedit_.isEmpty() || hadPreedit;
    if (target != nullptr && shouldSend) {
        QList<QInputMethodEvent::Attribute> attrs;
        if (!current_preedit_.isEmpty()) {
            const int preeditLen = static_cast<int>(current_preedit_.length());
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

        QInputMethodEvent imEvent(current_preedit_, attrs);
        if (!commitStr.isEmpty()) {
            imEvent.setCommitString(commitStr);
        }
        QCoreApplication::sendEvent(target, &imEvent);
    }

    my_ime_key_response_free(&resp);
    return handled;
}

void MyImeInputContext::reset() {
    if (client_ == nullptr) {
        return;
    }
    MyImeKeyResponse resp = my_ime_client_reset(client_);
    (void)applyResponse(focus_object_.data(), resp);
}

void MyImeInputContext::commit() {
    reset();
}

void MyImeInputContext::update(Qt::InputMethodQueries queries) {
    if (client_ == nullptr || focus_object_.isNull()) {
        return;
    }
    if (!queries.testFlag(Qt::ImCursorRectangle)) {
        return;
    }

    QInputMethodQueryEvent query(Qt::ImCursorRectangle);
    QCoreApplication::sendEvent(focus_object_.data(), &query);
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
    if (event == nullptr || client_ == nullptr || focus_object_.isNull() || !inputMethodAccepted()) {
        return false;
    }

    const QEvent::Type etype = event->type();
    if (etype != QEvent::KeyPress && etype != QEvent::KeyRelease) {
        return false;
    }

    const auto *keyEvent = static_cast<const QKeyEvent *>(event);
    const bool pressed = (etype == QEvent::KeyPress);
    const uint32_t keycode = normalizeScanCode(keyEvent->nativeScanCode());
    const uint32_t keysym = static_cast<uint32_t>(keyEvent->nativeVirtualKey());
    const uint32_t modifiers = mapModifiers(keyEvent->modifiers(), keyEvent->nativeModifiers());

    MyImeKeyResponse resp =
        my_ime_client_key_event(client_, keycode, keysym, modifiers, pressed);
    return applyResponse(focus_object_.data(), resp);
}

void MyImeInputContext::setFocusObject(QObject *object) {
    if (focus_object_.data() == object) {
        return;
    }

    if (!focus_object_.isNull() && client_ != nullptr) {
        MyImeKeyResponse resp = my_ime_client_focus_out(client_);
        (void)applyResponse(focus_object_.data(), resp);
    } else {
        current_preedit_.clear();
    }

    focus_object_ = object;

    if (!focus_object_.isNull() && client_ != nullptr) {
        my_ime_client_focus_in(client_);
    }
}
