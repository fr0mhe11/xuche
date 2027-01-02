#ifndef XUCHE_CLIENT_H
#define XUCHE_CLIENT_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Opaque thin-client handle communicating with xuche-daemon over Unix socket. */
typedef struct XucheClient XucheClient;

/** Frontend protocol identifier (must match Rust XucheProtocol). */
typedef enum XucheProtocol {
    XUCHE_PROTOCOL_WAYLAND = 0,
    XUCHE_PROTOCOL_GTK = 1,
    XUCHE_PROTOCOL_QT = 2,
    XUCHE_PROTOCOL_XIM = 3,
    XUCHE_PROTOCOL_IBUS = 4,
    XUCHE_PROTOCOL_TEST = 5
} XucheProtocol;

/** Modifier bitmask constants (1:1 with protocol::Modifiers). */
#define XUCHE_MOD_SHIFT     ((uint32_t)(1u << 0))
#define XUCHE_MOD_CTRL      ((uint32_t)(1u << 1))
#define XUCHE_MOD_ALT       ((uint32_t)(1u << 2))
#define XUCHE_MOD_SUPER     ((uint32_t)(1u << 3))
#define XUCHE_MOD_CAPS_LOCK ((uint32_t)(1u << 4))
#define XUCHE_MOD_ALT_GR    ((uint32_t)(1u << 5))
#define XUCHE_MOD_LEVEL5    ((uint32_t)(1u << 6))

/**
 * Atomic response from a key event, focus-out, or reset operation.
 *
 * - `commit`: NULL when nothing is committed; otherwise UTF-8 string owned by caller.
 * - `preedit`: NULL when unchanged; empty string ("") clears preedit; owned by caller.
 * Always release with `xuche_key_response_free(&resp)`.
 */
typedef struct XucheKeyResponse {
    bool handled;
    char *commit;
    char *preedit;
} XucheKeyResponse;

/**
 * Creates a new client using the default daemon socket directory.
 * Returns NULL if `protocol` is invalid.
 */
XucheClient *xuche_client_new(uint32_t protocol);

/**
 * Creates a new client targeting an explicit `socket_dir` (for isolated testing).
 * Returns NULL if `protocol` is invalid or `socket_dir` is NULL/empty.
 */
XucheClient *xuche_client_new_with_socket_dir(uint32_t protocol, const char *socket_dir);

/** Frees a client handle created by `xuche_client_new*`. NULL-safe. */
void xuche_client_free(XucheClient *client);

/**
 * Returns true if `client` currently holds an active daemon socket connection.
 * Returns false for NULL or after a Fail-Open disconnect.
 */
bool xuche_client_is_connected(const XucheClient *client);

/** Notifies the daemon that this input context gained focus. NULL-safe. */
void xuche_client_focus_in(XucheClient *client);

/**
 * Notifies the daemon that this input context lost focus and flushes preedit.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
XucheKeyResponse xuche_client_focus_out(XucheClient *client);

/**
 * Resets composition state and flushes any active preedit.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
XucheKeyResponse xuche_client_reset(XucheClient *client);

/**
 * Sends a key press/release event to the daemon.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
XucheKeyResponse xuche_client_key_event(
    XucheClient *client,
    uint32_t keycode,
    uint32_t keysym,
    uint32_t modifiers,
    bool pressed
);

/** Reports the widget cursor rectangle to the daemon. NULL-safe. */
void xuche_client_set_cursor_rect(
    XucheClient *client,
    int32_t x,
    int32_t y,
    int32_t w,
    int32_t h
);

/**
 * Frees `commit` and `preedit` strings in `resp` and sets both pointers to NULL.
 * Safe to call with NULL or repeatedly on the same struct.
 */
void xuche_key_response_free(XucheKeyResponse *resp);

#ifdef __cplusplus
}
#endif

#endif /* XUCHE_CLIENT_H */
