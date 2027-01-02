#include "plugin.hpp"

#include "input_context.hpp"

QPlatformInputContext *XuchePlatformInputContextPlugin::create(
    const QString &key,
    const QStringList &paramList
) {
    Q_UNUSED(paramList);
    if (key.compare(QStringLiteral("xuche"), Qt::CaseInsensitive) == 0) {
        return new XucheInputContext();
    }
    return nullptr;
}
