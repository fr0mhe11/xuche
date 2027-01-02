#pragma once

#include <QString>
#include <QStringList>
#include <QtPlugin>
#include <qpa/qplatforminputcontextplugin_p.h>

class XuchePlatformInputContextPlugin : public QPlatformInputContextPlugin {
    Q_OBJECT
    Q_PLUGIN_METADATA(IID QPlatformInputContextFactoryInterface_iid FILE "xuche.json")

public:
    XuchePlatformInputContextPlugin() = default;
    ~XuchePlatformInputContextPlugin() override = default;

    QPlatformInputContext *create(const QString &key, const QStringList &paramList) override;
};
