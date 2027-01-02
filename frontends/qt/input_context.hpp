#pragma once

#include <QPointer>
#include <QString>
#include <qpa/qplatforminputcontext.h>

#include "xuche_client.h"

class XucheInputContext : public QPlatformInputContext {
    Q_OBJECT

public:
    XucheInputContext();
    ~XucheInputContext() override;

    bool isValid() const override;
    void reset() override;
    void commit() override;
    void update(Qt::InputMethodQueries queries) override;
    bool filterEvent(const QEvent *event) override;
    void setFocusObject(QObject *object) override;

private:
    bool applyResponse(QObject *target, XucheKeyResponse &resp);

    XucheClient *client_ = nullptr;
    QPointer<QObject> focus_object_;
    bool has_focus_object_ = false;
    bool level5_held_ = false;
    QString current_preedit_;
};
