#pragma once

#include <QString>
#include <QStringList>
#include <QtPlugin>
#include <qpa/qplatforminputcontextplugin_p.h>

class MyImePlatformInputContextPlugin : public QPlatformInputContextPlugin {
    Q_OBJECT
    Q_PLUGIN_METADATA(IID QPlatformInputContextFactoryInterface_iid FILE "my-ime.json")

public:
    MyImePlatformInputContextPlugin() = default;
    ~MyImePlatformInputContextPlugin() override = default;

    QPlatformInputContext *create(const QString &key, const QStringList &paramList) override;
};
