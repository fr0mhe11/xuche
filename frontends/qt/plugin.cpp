#include "plugin.hpp"

#include "input_context.hpp"

QPlatformInputContext *MyImePlatformInputContextPlugin::create(
    const QString &key,
    const QStringList &paramList
) {
    Q_UNUSED(paramList);
    if (key.compare(QStringLiteral("my-ime"), Qt::CaseInsensitive) == 0) {
        return new MyImeInputContext();
    }
    return nullptr;
}
