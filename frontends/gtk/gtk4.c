/* GTK4 thin-client GIO IM module delegating all Hangul logic to libxuche_client. */

#include <gio/gio.h>

#include "common.h"

#include <gtk/gtkimmodule.h>

static GType xuche_gtk4_type = 0;
static GObjectClass *xuche_gtk4_parent_class = NULL;

static gboolean xuche_gtk4_filter_keypress(GtkIMContext *context, GdkEvent *event) {
    if (event == NULL) {
        return FALSE;
    }

    GdkEventType etype = gdk_event_get_event_type(event);
    if (etype != GDK_KEY_PRESS && etype != GDK_KEY_RELEASE) {
        return FALSE;
    }

    XucheGtkContext *self = (XucheGtkContext *)context;
    if (xuche_gtk_is_sensitive_purpose(context)) {
        if (self->preedit_visible) {
            xuche_gtk_common_reset(self);
        }
        if (self->fallback != NULL) {
            g_object_ref(self);
            gboolean fallback_handled = gtk_im_context_filter_keypress(self->fallback, event);
            g_object_unref(self);
            return fallback_handled;
        }
        return FALSE;
    }

    bool pressed = (etype == GDK_KEY_PRESS);
    uint32_t keycode = xuche_normalize_keycode((guint16)gdk_key_event_get_keycode(event));
    uint32_t keysym = (uint32_t)gdk_key_event_get_keyval(event);
    uint32_t modifiers = xuche_gdk_modifiers_to_flags(gdk_event_get_modifier_state(event));
    guint level = gdk_key_event_get_level(event);
    if (level == 2u || level == 3u) {
        modifiers |= XUCHE_MOD_ALT_GR;
    } else if (level >= 4u) {
        modifiers |= XUCHE_MOD_LEVEL5;
    }
    xuche_gtk_track_level_modifiers(self, keysym, pressed, &modifiers);

    XucheKeyResponse resp =
        xuche_client_key_event(self->client, keycode, keysym, modifiers, pressed);
    if (xuche_gtk_apply_response(self, &resp)) {
        return TRUE;
    }

    if (self->fallback != NULL) {
        g_object_ref(self);
        gboolean fallback_handled = gtk_im_context_filter_keypress(self->fallback, event);
        g_object_unref(self);
        return fallback_handled;
    }
    return FALSE;
}

static void xuche_gtk4_focus_in(GtkIMContext *context) {
    xuche_gtk_common_focus_in((XucheGtkContext *)context);
}

static void xuche_gtk4_focus_out(GtkIMContext *context) {
    xuche_gtk_common_focus_out((XucheGtkContext *)context);
}

static void xuche_gtk4_reset(GtkIMContext *context) {
    xuche_gtk_common_reset((XucheGtkContext *)context);
}

static void xuche_gtk4_set_cursor_location(GtkIMContext *context, GdkRectangle *area) {
    xuche_gtk_common_set_cursor_location((XucheGtkContext *)context, area);
}

static void xuche_gtk4_get_preedit_string(
    GtkIMContext *context,
    gchar **str,
    PangoAttrList **attrs,
    gint *cursor_pos
) {
    xuche_gtk_common_get_preedit_string((XucheGtkContext *)context, str, attrs, cursor_pos);
}

static void xuche_gtk4_finalize(GObject *obj) {
    xuche_gtk_common_finalize((XucheGtkContext *)obj);
    if (xuche_gtk4_parent_class != NULL && xuche_gtk4_parent_class->finalize != NULL) {
        xuche_gtk4_parent_class->finalize(obj);
    }
}

static void xuche_gtk4_class_init(gpointer g_class, gpointer class_data) {
    (void)class_data;

    GtkIMContextClass *im_class = GTK_IM_CONTEXT_CLASS(g_class);
    im_class->filter_keypress = xuche_gtk4_filter_keypress;
    im_class->focus_in = xuche_gtk4_focus_in;
    im_class->focus_out = xuche_gtk4_focus_out;
    im_class->reset = xuche_gtk4_reset;
    im_class->set_cursor_location = xuche_gtk4_set_cursor_location;
    im_class->get_preedit_string = xuche_gtk4_get_preedit_string;

    xuche_gtk4_parent_class = G_OBJECT_CLASS(g_type_class_peek_parent(g_class));

    GObjectClass *object_class = G_OBJECT_CLASS(g_class);
    object_class->finalize = xuche_gtk4_finalize;
}

static void xuche_gtk4_instance_init(GTypeInstance *instance, gpointer g_class) {
    (void)g_class;
    xuche_gtk_common_init((XucheGtkContext *)instance);
}

static void xuche_gtk4_register_type(GTypeModule *type_module) {
    if (xuche_gtk4_type != 0) {
        return;
    }

    static const GTypeInfo type_info = {
        .class_size = sizeof(XucheGtkContextClass),
        .base_init = NULL,
        .base_finalize = NULL,
        .class_init = xuche_gtk4_class_init,
        .class_finalize = NULL,
        .class_data = NULL,
        .instance_size = sizeof(XucheGtkContext),
        .n_preallocs = 0,
        .instance_init = xuche_gtk4_instance_init,
        .value_table = NULL,
    };

    xuche_gtk4_type = g_type_module_register_type(
        type_module,
        GTK_TYPE_IM_CONTEXT,
        "XucheGtk4IMContext",
        &type_info,
        0
    );
}

G_MODULE_EXPORT void g_io_module_load(GIOModule *module) {
    GTypeModule *type_module = G_TYPE_MODULE(module);
    g_type_module_use(type_module);

    if (xuche_gtk4_type == 0) {
        xuche_gtk4_register_type(type_module);
        g_io_extension_point_implement(
            GTK_IM_MODULE_EXTENSION_POINT_NAME,
            xuche_gtk4_type,
            "xuche",
            50
        );
    }
}

G_MODULE_EXPORT void g_io_module_unload(GIOModule *module) {
    (void)module;
}

G_MODULE_EXPORT char **g_io_module_query(void) {
    char *eps[] = {
        GTK_IM_MODULE_EXTENSION_POINT_NAME,
        NULL,
    };
    return g_strdupv(eps);
}
