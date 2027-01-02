/* GTK3 thin-client IM module delegating all Hangul logic to libxuche_client. */

#include <gtk/gtkimmodule.h>

#include "common.h"

static GType xuche_gtk3_type = 0;
static GObjectClass *xuche_gtk3_parent_class = NULL;

static gboolean xuche_gtk3_filter_keypress(GtkIMContext *context, GdkEventKey *event) {
    if (event == NULL) {
        return FALSE;
    }
    if (event->type != GDK_KEY_PRESS && event->type != GDK_KEY_RELEASE) {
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

    bool pressed = (event->type == GDK_KEY_PRESS);
    uint32_t keycode = xuche_normalize_keycode(event->hardware_keycode);
    uint32_t keysym = (uint32_t)event->keyval;
    uint32_t modifiers = xuche_gdk_modifiers_to_flags((GdkModifierType)event->state);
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

static void xuche_gtk3_focus_in(GtkIMContext *context) {
    xuche_gtk_common_focus_in((XucheGtkContext *)context);
}

static void xuche_gtk3_focus_out(GtkIMContext *context) {
    xuche_gtk_common_focus_out((XucheGtkContext *)context);
}

static void xuche_gtk3_reset(GtkIMContext *context) {
    xuche_gtk_common_reset((XucheGtkContext *)context);
}

static void xuche_gtk3_set_cursor_location(GtkIMContext *context, GdkRectangle *area) {
    xuche_gtk_common_set_cursor_location((XucheGtkContext *)context, area);
}

static void xuche_gtk3_get_preedit_string(
    GtkIMContext *context,
    gchar **str,
    PangoAttrList **attrs,
    gint *cursor_pos
) {
    xuche_gtk_common_get_preedit_string((XucheGtkContext *)context, str, attrs, cursor_pos);
}

static void xuche_gtk3_finalize(GObject *obj) {
    xuche_gtk_common_finalize((XucheGtkContext *)obj);
    if (xuche_gtk3_parent_class != NULL && xuche_gtk3_parent_class->finalize != NULL) {
        xuche_gtk3_parent_class->finalize(obj);
    }
}

static void xuche_gtk3_class_init(gpointer g_class, gpointer class_data) {
    (void)class_data;

    GtkIMContextClass *im_class = GTK_IM_CONTEXT_CLASS(g_class);
    im_class->filter_keypress = xuche_gtk3_filter_keypress;
    im_class->focus_in = xuche_gtk3_focus_in;
    im_class->focus_out = xuche_gtk3_focus_out;
    im_class->reset = xuche_gtk3_reset;
    im_class->set_cursor_location = xuche_gtk3_set_cursor_location;
    im_class->get_preedit_string = xuche_gtk3_get_preedit_string;

    xuche_gtk3_parent_class = G_OBJECT_CLASS(g_type_class_peek_parent(g_class));

    GObjectClass *object_class = G_OBJECT_CLASS(g_class);
    object_class->finalize = xuche_gtk3_finalize;
}

static void xuche_gtk3_instance_init(GTypeInstance *instance, gpointer g_class) {
    (void)g_class;
    xuche_gtk_common_init((XucheGtkContext *)instance);
}

static void xuche_gtk3_register_type(GTypeModule *type_module) {
    if (xuche_gtk3_type != 0) {
        return;
    }

    static const GTypeInfo type_info = {
        .class_size = sizeof(XucheGtkContextClass),
        .base_init = NULL,
        .base_finalize = NULL,
        .class_init = xuche_gtk3_class_init,
        .class_finalize = NULL,
        .class_data = NULL,
        .instance_size = sizeof(XucheGtkContext),
        .n_preallocs = 0,
        .instance_init = xuche_gtk3_instance_init,
        .value_table = NULL,
    };

    xuche_gtk3_type = g_type_module_register_type(
        type_module,
        GTK_TYPE_IM_CONTEXT,
        "XucheGtk3IMContext",
        &type_info,
        0
    );
}

static const GtkIMContextInfo XUCHE_GTK3_INFO = {
    .context_id = "xuche",
    .context_name = "xuche (Korean IME)",
    .domain = "xuche",
    .domain_dirname = "/usr/share/locale",
    .default_locales = "ko:*",
};

static const GtkIMContextInfo *XUCHE_GTK3_INFOS[] = { &XUCHE_GTK3_INFO };

G_MODULE_EXPORT void im_module_list(const GtkIMContextInfo ***contexts, int *n_contexts) {
    *contexts = XUCHE_GTK3_INFOS;
    *n_contexts = (int)G_N_ELEMENTS(XUCHE_GTK3_INFOS);
}

G_MODULE_EXPORT void im_module_init(GTypeModule *type_module) {
    g_type_module_use(type_module);
    xuche_gtk3_register_type(type_module);
}

G_MODULE_EXPORT void im_module_exit(void) {}

G_MODULE_EXPORT GtkIMContext *im_module_create(const gchar *context_id) {
    if (g_strcmp0(context_id, "xuche") == 0 && xuche_gtk3_type != 0) {
        return GTK_IM_CONTEXT(g_object_new(xuche_gtk3_type, NULL));
    }
    return NULL;
}
