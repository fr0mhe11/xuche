#ifndef MY_IME_GTK_COMMON_H
#define MY_IME_GTK_COMMON_H

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include <gtk/gtk.h>

#include "my_ime_client.h"

typedef struct _MyImeGtkContext {
    GtkIMContext parent_instance;
    MyImeClient *client;
    GtkIMContext *fallback;
    gchar *preedit;
    gboolean preedit_visible;
    gboolean fallback_preedit_visible;
    gboolean altgr_held;
    gboolean level5_held;
    uint64_t reset_generation;
} MyImeGtkContext;

#define MY_IME_KEYSYM_ISO_LEVEL3_SHIFT 0xfe03u
#define MY_IME_KEYSYM_ISO_LEVEL5_SHIFT 0xfe11u
#define MY_IME_KEYSYM_MODE_SWITCH      0xff7eu

typedef struct _MyImeGtkContextClass {
    GtkIMContextClass parent_class;
} MyImeGtkContextClass;

/* Returns true when the focused widget requests a password or PIN (must bypass IME). */
static inline gboolean my_ime_gtk_is_sensitive_purpose(GtkIMContext *context) {
    GtkInputPurpose purpose = GTK_INPUT_PURPOSE_FREE_FORM;
    g_object_get(context, "input-purpose", &purpose, NULL);
    return (purpose == GTK_INPUT_PURPOSE_PASSWORD || purpose == GTK_INPUT_PURPOSE_PIN);
}

/* XKB/GDK hardware keycodes are evdev + 8; normalize back to evdev range. */
static inline uint32_t my_ime_normalize_keycode(guint16 hardware_keycode) {
    return hardware_keycode >= 8u ? (uint32_t)(hardware_keycode - 8u) : (uint32_t)hardware_keycode;
}

/* Maps GDK modifier state to protocol::Modifiers / MY_IME_MOD_* bitmask. */
static inline uint32_t my_ime_gdk_modifiers_to_flags(GdkModifierType state) {
    uint32_t mods = 0u;
    if ((state & GDK_SHIFT_MASK) != 0) {
        mods |= MY_IME_MOD_SHIFT;
    }
    if ((state & GDK_CONTROL_MASK) != 0) {
        mods |= MY_IME_MOD_CTRL;
    }
#if GTK_CHECK_VERSION(4, 0, 0)
    if ((state & GDK_ALT_MASK) != 0) {
        mods |= MY_IME_MOD_ALT;
    }
    if ((state & GDK_SUPER_MASK) != 0) {
        mods |= MY_IME_MOD_SUPER;
    }
    /* GTK4 removed GDK_MOD5_MASK from GdkModifierType, but X11 still sets bit 7. */
    if (((uint32_t)state & (1u << 7)) != 0u) {
        mods |= MY_IME_MOD_ALT_GR;
    }
#else
    if ((state & GDK_MOD1_MASK) != 0) {
        mods |= MY_IME_MOD_ALT;
    }
    if ((state & (GDK_SUPER_MASK | GDK_MOD4_MASK)) != 0) {
        mods |= MY_IME_MOD_SUPER;
    }
    if ((state & GDK_MOD5_MASK) != 0) {
        mods |= MY_IME_MOD_ALT_GR;
    }
#endif
    if ((state & GDK_LOCK_MASK) != 0) {
        mods |= MY_IME_MOD_CAPS_LOCK;
    }
    return mods;
}

/* Tracks ISO_Level3_Shift (AltGr) and ISO_Level5_Shift hold state so GTK4 Wayland
 * (which strips Mod5 from GdkModifierType) and Level5 (without blindly mapping Mod3,
 * which some keymaps bind to ScrollLock) report consistent flags matching
 * `config::self_modifier_for_keysym`.
 */
static inline void my_ime_gtk_track_level_modifiers(
    MyImeGtkContext *self,
    uint32_t keysym,
    bool pressed,
    uint32_t *mods
) {
    if (keysym == MY_IME_KEYSYM_ISO_LEVEL3_SHIFT || keysym == MY_IME_KEYSYM_MODE_SWITCH) {
        self->altgr_held = pressed ? TRUE : FALSE;
        if (pressed) {
            *mods |= MY_IME_MOD_ALT_GR;
        } else {
            *mods &= ~MY_IME_MOD_ALT_GR;
        }
    } else if (self->altgr_held) {
        *mods |= MY_IME_MOD_ALT_GR;
    }

    if (keysym == MY_IME_KEYSYM_ISO_LEVEL5_SHIFT) {
        self->level5_held = pressed ? TRUE : FALSE;
        if (pressed) {
            *mods |= MY_IME_MOD_LEVEL5;
        } else {
            *mods &= ~MY_IME_MOD_LEVEL5;
        }
    } else if (self->level5_held) {
        *mods |= MY_IME_MOD_LEVEL5;
    }
}

/* Updates local preedit buffer and emits GTK preedit lifecycle signals in strict order:
 * - empty -> non-empty: preedit-start -> preedit-changed
 * - non-empty -> empty: preedit-changed -> preedit-end
 * - non-empty -> non-empty: preedit-changed
 */
static inline void my_ime_gtk_set_preedit(MyImeGtkContext *self, const char *text) {
    const char *safe_text = (text != NULL) ? text : "";
    gboolean now_visible = (safe_text[0] != '\0');

    /* If fallback (dead-key / compose) preedit is active when entering Hangul
     * preedit, reset fallback first so `preedit-start` is never emitted twice. */
    if (!self->preedit_visible && now_visible && self->fallback_preedit_visible) {
        if (self->fallback != NULL) {
            gtk_im_context_reset(self->fallback);
        }
        if (self->fallback_preedit_visible) {
            self->fallback_preedit_visible = FALSE;
            g_signal_emit_by_name(self, "preedit-end");
        }
    }

    g_free(self->preedit);
    self->preedit = g_strdup(safe_text);

    if (!self->preedit_visible && now_visible) {
        self->preedit_visible = TRUE;
        g_signal_emit_by_name(self, "preedit-start");
        g_signal_emit_by_name(self, "preedit-changed");
    } else if (self->preedit_visible && !now_visible) {
        self->preedit_visible = FALSE;
        g_signal_emit_by_name(self, "preedit-changed");
        g_signal_emit_by_name(self, "preedit-end");
    } else if (self->preedit_visible && now_visible) {
        g_signal_emit_by_name(self, "preedit-changed");
    }
}

/* Applies an atomic MyImeKeyResponse to the GTK IM context and always frees resp.
 *
 * Preedit is cleared BEFORE emitting "commit" and `self` is ref-guarded so a
 * re-entrant gtk_im_context_reset() or context destruction inside the client's
 * commit handler cannot cause double-commits or use-after-free.
 */
static inline gboolean my_ime_gtk_apply_response(MyImeGtkContext *self, MyImeKeyResponse *resp) {
    gboolean handled = resp->handled ? TRUE : FALSE;
    gboolean has_commit = (resp->commit != NULL && resp->commit[0] != '\0');
    gboolean has_preedit = (resp->preedit != NULL);

    gchar *commit_copy = has_commit ? g_strdup(resp->commit) : NULL;
    gchar *preedit_copy = has_preedit ? g_strdup(resp->preedit) : NULL;

    my_ime_key_response_free(resp);

    g_object_ref(self);

    if (commit_copy != NULL) {
        uint64_t gen_before = self->reset_generation;
        if (self->preedit_visible) {
            my_ime_gtk_set_preedit(self, "");
        }
        g_signal_emit_by_name(self, "commit", commit_copy);
        /* Skip restoring preedit_copy if a re-entrant reset()/focus_out() ran inside "commit". */
        if (preedit_copy != NULL && preedit_copy[0] != '\0' && self->reset_generation == gen_before) {
            my_ime_gtk_set_preedit(self, preedit_copy);
        }
    } else if (preedit_copy != NULL) {
        my_ime_gtk_set_preedit(self, preedit_copy);
    } else if (self->preedit_visible && !my_ime_client_is_connected(self->client)) {
        /* Daemon disconnected mid-composition (Fail-Open): clear stale underline
         * without disturbing live preedit on normal modifier-only bypasses. */
        my_ime_gtk_set_preedit(self, "");
    }

    g_object_unref(self);
    g_free(commit_copy);
    g_free(preedit_copy);

    return handled;
}

static void my_ime_gtk_fallback_commit_cb(
    GtkIMContext *fallback,
    const gchar *text,
    gpointer user_data
) {
    (void)fallback;
    MyImeGtkContext *self = (MyImeGtkContext *)user_data;
    if (text != NULL && text[0] != '\0') {
        g_signal_emit_by_name(self, "commit", text);
    }
}

static void my_ime_gtk_fallback_preedit_start_cb(GtkIMContext *fallback, gpointer user_data) {
    (void)fallback;
    MyImeGtkContext *self = (MyImeGtkContext *)user_data;
    if (self->fallback_preedit_visible) {
        return;
    }
    self->fallback_preedit_visible = TRUE;
    if (!self->preedit_visible) {
        g_signal_emit_by_name(self, "preedit-start");
    }
}

static void my_ime_gtk_fallback_preedit_changed_cb(GtkIMContext *fallback, gpointer user_data) {
    (void)fallback;
    MyImeGtkContext *self = (MyImeGtkContext *)user_data;
    if (!self->preedit_visible) {
        g_signal_emit_by_name(self, "preedit-changed");
    }
}

static void my_ime_gtk_fallback_preedit_end_cb(GtkIMContext *fallback, gpointer user_data) {
    (void)fallback;
    MyImeGtkContext *self = (MyImeGtkContext *)user_data;
    if (!self->fallback_preedit_visible) {
        return;
    }
    self->fallback_preedit_visible = FALSE;
    if (!self->preedit_visible) {
        g_signal_emit_by_name(self, "preedit-end");
    }
}

static inline void my_ime_gtk_common_init(MyImeGtkContext *self) {
    self->client = my_ime_client_new(MY_IME_PROTOCOL_GTK);
    self->fallback = gtk_im_context_simple_new();
    if (self->fallback != NULL) {
        g_signal_connect(
            self->fallback,
            "commit",
            G_CALLBACK(my_ime_gtk_fallback_commit_cb),
            self
        );
        g_signal_connect(
            self->fallback,
            "preedit-start",
            G_CALLBACK(my_ime_gtk_fallback_preedit_start_cb),
            self
        );
        g_signal_connect(
            self->fallback,
            "preedit-changed",
            G_CALLBACK(my_ime_gtk_fallback_preedit_changed_cb),
            self
        );
        g_signal_connect(
            self->fallback,
            "preedit-end",
            G_CALLBACK(my_ime_gtk_fallback_preedit_end_cb),
            self
        );
    }
    self->preedit = g_strdup("");
    self->preedit_visible = FALSE;
    self->fallback_preedit_visible = FALSE;
    self->altgr_held = FALSE;
    self->level5_held = FALSE;
    self->reset_generation = 0u;
}

static inline void my_ime_gtk_common_finalize(MyImeGtkContext *self) {
    if (self->fallback != NULL) {
        g_signal_handlers_disconnect_by_data(self->fallback, self);
        g_clear_object(&self->fallback);
    }
    my_ime_client_free(self->client);
    self->client = NULL;
    g_free(self->preedit);
    self->preedit = NULL;
    self->preedit_visible = FALSE;
    self->fallback_preedit_visible = FALSE;
    self->altgr_held = FALSE;
    self->level5_held = FALSE;
}

static inline void my_ime_gtk_common_focus_in(MyImeGtkContext *self) {
    self->altgr_held = FALSE;
    self->level5_held = FALSE;
    if (!my_ime_gtk_is_sensitive_purpose(GTK_IM_CONTEXT(self))) {
        my_ime_client_focus_in(self->client);
    }
    if (self->fallback != NULL) {
        gtk_im_context_focus_in(self->fallback);
    }
}

static inline void my_ime_gtk_common_focus_out(MyImeGtkContext *self) {
    self->reset_generation++;
    self->altgr_held = FALSE;
    self->level5_held = FALSE;
    MyImeKeyResponse resp = my_ime_client_focus_out(self->client);
    (void)my_ime_gtk_apply_response(self, &resp);
    if (self->fallback != NULL) {
        gtk_im_context_focus_out(self->fallback);
    }
}

static inline void my_ime_gtk_common_reset(MyImeGtkContext *self) {
    self->reset_generation++;
    self->altgr_held = FALSE;
    self->level5_held = FALSE;
    MyImeKeyResponse resp = my_ime_client_reset(self->client);
    (void)my_ime_gtk_apply_response(self, &resp);
    if (self->fallback != NULL) {
        gtk_im_context_reset(self->fallback);
    }
}

static inline void my_ime_gtk_common_set_cursor_location(
    MyImeGtkContext *self,
    const GdkRectangle *area
) {
    if (area == NULL) {
        return;
    }
    my_ime_client_set_cursor_rect(self->client, area->x, area->y, area->width, area->height);
}

/* GTK contract:
 * - `*cursor_pos` is measured in Unicode characters (`g_utf8_strlen`).
 * - Pango underline attribute `[start_index, end_index)` is in UTF-8 bytes (`strlen`).
 */
static inline void my_ime_gtk_common_get_preedit_string(
    MyImeGtkContext *self,
    gchar **str,
    PangoAttrList **attrs,
    gint *cursor_pos
) {
    if (!self->preedit_visible && self->fallback_preedit_visible && self->fallback != NULL) {
        gtk_im_context_get_preedit_string(self->fallback, str, attrs, cursor_pos);
        return;
    }

    const gchar *text = (self->preedit != NULL) ? self->preedit : "";
    size_t byte_len = strlen(text);

    if (str != NULL) {
        *str = g_strdup(text);
    }
    if (cursor_pos != NULL) {
        *cursor_pos = (gint)g_utf8_strlen(text, (gssize)byte_len);
    }
    if (attrs != NULL) {
        *attrs = pango_attr_list_new();
        if (byte_len > 0) {
            PangoAttribute *underline = pango_attr_underline_new(PANGO_UNDERLINE_SINGLE);
            underline->start_index = 0u;
            underline->end_index = (guint)byte_len;
            pango_attr_list_insert(*attrs, underline);
        }
    }
}

#endif /* MY_IME_GTK_COMMON_H */
