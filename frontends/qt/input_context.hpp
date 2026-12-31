#pragma once

#include <QPointer>
#include <QString>
#include <qpa/qplatforminputcontext.h>

#include "my_ime_client.h"

class MyImeInputContext : public QPlatformInputContext {
    Q_OBJECT

public:
    MyImeInputContext();
    ~MyImeInputContext() override;

    bool isValid() const override;
    void reset() override;
    void commit() override;
    void update(Qt::InputMethodQueries queries) override;
    bool filterEvent(const QEvent *event) override;
    void setFocusObject(QObject *object) override;

private:
    bool applyResponse(QObject *target, MyImeKeyResponse &resp);
    void clearSuppressedToggleRepeat();

    MyImeClient *client_ = nullptr;
    QPointer<QObject> focus_object_;
    bool has_focus_object_ = false;
    QString current_preedit_;
    bool has_suppressed_toggle_repeat_ = false;
    uint32_t suppressed_toggle_keycode_ = 0;
    int suppressed_toggle_qt_key_ = 0;
};
