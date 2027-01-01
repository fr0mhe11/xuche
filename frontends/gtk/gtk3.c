/* GTK3 thin-client IM module delegating all Hangul logic to libmy_ime_client. */

#include <gtk/gtkimmodule.h>

#include "common.h"

static GType my_ime_gtk3_type = 0;
static GObjectClass *my_ime_gtk3_parent_class = NULL;

static gboolean my_ime_gtk3_filter_keypress(GtkIMContext *context, GdkEventKey *event) {
    if (event == NULL) {
        return FALSE;
    }
    if (event->type != GDK_KEY_PRESS && event->type != GDK_KEY_RELEASE) {
        return FALSE;
    }

    MyImeGtkContext *self = (MyImeGtkContext *)context;
    if (my_ime_gtk_is_sensitive_purpose(context)) {
        if (self->preedit_visible) {
            my_ime_gtk_common_reset(self);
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
    uint32_t keycode = my_ime_normalize_keycode(event->hardware_keycode);
    uint32_t keysym = (uint32_t)event->keyval;
    uint32_t modifiers = my_ime_gdk_modifiers_to_flags((GdkModifierType)event->state);
    my_ime_gtk_track_level_modifiers(self, keysym, pressed, &modifiers);

    MyImeKeyResponse resp =
        my_ime_client_key_event(self->client, keycode, keysym, modifiers, pressed);
    if (my_ime_gtk_apply_response(self, &resp)) {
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

static void my_ime_gtk3_focus_in(GtkIMContext *context) {
    my_ime_gtk_common_focus_in((MyImeGtkContext *)context);
}

static void my_ime_gtk3_focus_out(GtkIMContext *context) {
    my_ime_gtk_common_focus_out((MyImeGtkContext *)context);
}

static void my_ime_gtk3_reset(GtkIMContext *context) {
    my_ime_gtk_common_reset((MyImeGtkContext *)context);
}

static void my_ime_gtk3_set_cursor_location(GtkIMContext *context, GdkRectangle *area) {
    my_ime_gtk_common_set_cursor_location((MyImeGtkContext *)context, area);
}

static void my_ime_gtk3_get_preedit_string(
    GtkIMContext *context,
    gchar **str,
    PangoAttrList **attrs,
    gint *cursor_pos
) {
    my_ime_gtk_common_get_preedit_string((MyImeGtkContext *)context, str, attrs, cursor_pos);
}

static void my_ime_gtk3_finalize(GObject *obj) {
    my_ime_gtk_common_finalize((MyImeGtkContext *)obj);
    if (my_ime_gtk3_parent_class != NULL && my_ime_gtk3_parent_class->finalize != NULL) {
        my_ime_gtk3_parent_class->finalize(obj);
    }
}

static void my_ime_gtk3_class_init(gpointer g_class, gpointer class_data) {
    (void)class_data;

    GtkIMContextClass *im_class = GTK_IM_CONTEXT_CLASS(g_class);
    im_class->filter_keypress = my_ime_gtk3_filter_keypress;
    im_class->focus_in = my_ime_gtk3_focus_in;
    im_class->focus_out = my_ime_gtk3_focus_out;
    im_class->reset = my_ime_gtk3_reset;
    im_class->set_cursor_location = my_ime_gtk3_set_cursor_location;
    im_class->get_preedit_string = my_ime_gtk3_get_preedit_string;

    my_ime_gtk3_parent_class = G_OBJECT_CLASS(g_type_class_peek_parent(g_class));

    GObjectClass *object_class = G_OBJECT_CLASS(g_class);
    object_class->finalize = my_ime_gtk3_finalize;
}

static void my_ime_gtk3_instance_init(GTypeInstance *instance, gpointer g_class) {
    (void)g_class;
    my_ime_gtk_common_init((MyImeGtkContext *)instance);
}

static void my_ime_gtk3_register_type(GTypeModule *type_module) {
    if (my_ime_gtk3_type != 0) {
        return;
    }

    static const GTypeInfo type_info = {
        .class_size = sizeof(MyImeGtkContextClass),
        .base_init = NULL,
        .base_finalize = NULL,
        .class_init = my_ime_gtk3_class_init,
        .class_finalize = NULL,
        .class_data = NULL,
        .instance_size = sizeof(MyImeGtkContext),
        .n_preallocs = 0,
        .instance_init = my_ime_gtk3_instance_init,
        .value_table = NULL,
    };

    my_ime_gtk3_type = g_type_module_register_type(
        type_module,
        GTK_TYPE_IM_CONTEXT,
        "MyImeGtk3IMContext",
        &type_info,
        0
    );
}

static const GtkIMContextInfo MY_IME_GTK3_INFO = {
    .context_id = "my-ime",
    .context_name = "my-ime (Korean IME)",
    .domain = "my-ime",
    .domain_dirname = "/usr/share/locale",
    .default_locales = "ko:*",
};

static const GtkIMContextInfo *MY_IME_GTK3_INFOS[] = { &MY_IME_GTK3_INFO };

G_MODULE_EXPORT void im_module_list(const GtkIMContextInfo ***contexts, int *n_contexts) {
    *contexts = MY_IME_GTK3_INFOS;
    *n_contexts = (int)G_N_ELEMENTS(MY_IME_GTK3_INFOS);
}

G_MODULE_EXPORT void im_module_init(GTypeModule *type_module) {
    g_type_module_use(type_module);
    my_ime_gtk3_register_type(type_module);
}

G_MODULE_EXPORT void im_module_exit(void) {}

G_MODULE_EXPORT GtkIMContext *im_module_create(const gchar *context_id) {
    if (g_strcmp0(context_id, "my-ime") == 0 && my_ime_gtk3_type != 0) {
        return GTK_IM_CONTEXT(g_object_new(my_ime_gtk3_type, NULL));
    }
    return NULL;
}
