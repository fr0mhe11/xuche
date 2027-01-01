#ifndef MY_IME_CLIENT_H
#define MY_IME_CLIENT_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Opaque thin-client handle communicating with my-ime-daemon over Unix socket. */
typedef struct MyImeClient MyImeClient;

/** Frontend protocol identifier (must match Rust MyImeProtocol). */
typedef enum MyImeProtocol {
    MY_IME_PROTOCOL_WAYLAND = 0,
    MY_IME_PROTOCOL_GTK = 1,
    MY_IME_PROTOCOL_QT = 2,
    MY_IME_PROTOCOL_XIM = 3,
    MY_IME_PROTOCOL_IBUS = 4,
    MY_IME_PROTOCOL_TEST = 5
} MyImeProtocol;

/** Modifier bitmask constants (1:1 with protocol::Modifiers). */
#define MY_IME_MOD_SHIFT     ((uint32_t)(1u << 0))
#define MY_IME_MOD_CTRL      ((uint32_t)(1u << 1))
#define MY_IME_MOD_ALT       ((uint32_t)(1u << 2))
#define MY_IME_MOD_SUPER     ((uint32_t)(1u << 3))
#define MY_IME_MOD_CAPS_LOCK ((uint32_t)(1u << 4))
#define MY_IME_MOD_ALT_GR    ((uint32_t)(1u << 5))
#define MY_IME_MOD_LEVEL5    ((uint32_t)(1u << 6))

/**
 * Atomic response from a key event, focus-out, or reset operation.
 *
 * - `commit`: NULL when nothing is committed; otherwise UTF-8 string owned by caller.
 * - `preedit`: NULL when unchanged; empty string ("") clears preedit; owned by caller.
 * Always release with `my_ime_key_response_free(&resp)`.
 */
typedef struct MyImeKeyResponse {
    bool handled;
    char *commit;
    char *preedit;
} MyImeKeyResponse;

/**
 * Creates a new client using the default daemon socket directory.
 * Returns NULL if `protocol` is invalid.
 */
MyImeClient *my_ime_client_new(uint32_t protocol);

/**
 * Creates a new client targeting an explicit `socket_dir` (for isolated testing).
 * Returns NULL if `protocol` is invalid or `socket_dir` is NULL/empty.
 */
MyImeClient *my_ime_client_new_with_socket_dir(uint32_t protocol, const char *socket_dir);

/** Frees a client handle created by `my_ime_client_new*`. NULL-safe. */
void my_ime_client_free(MyImeClient *client);

/**
 * Returns true if `client` currently holds an active daemon socket connection.
 * Returns false for NULL or after a Fail-Open disconnect.
 */
bool my_ime_client_is_connected(const MyImeClient *client);

/** Notifies the daemon that this input context gained focus. NULL-safe. */
void my_ime_client_focus_in(MyImeClient *client);

/**
 * Notifies the daemon that this input context lost focus and flushes preedit.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
MyImeKeyResponse my_ime_client_focus_out(MyImeClient *client);

/**
 * Resets composition state and flushes any active preedit.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
MyImeKeyResponse my_ime_client_reset(MyImeClient *client);

/**
 * Sends a key press/release event to the daemon.
 * Returns Fail-Open (`handled=false, commit=NULL, preedit=NULL`) on error/NULL.
 */
MyImeKeyResponse my_ime_client_key_event(
    MyImeClient *client,
    uint32_t keycode,
    uint32_t keysym,
    uint32_t modifiers,
    bool pressed
);

/** Reports the widget cursor rectangle to the daemon. NULL-safe. */
void my_ime_client_set_cursor_rect(
    MyImeClient *client,
    int32_t x,
    int32_t y,
    int32_t w,
    int32_t h
);

/**
 * Frees `commit` and `preedit` strings in `resp` and sets both pointers to NULL.
 * Safe to call with NULL or repeatedly on the same struct.
 */
void my_ime_key_response_free(MyImeKeyResponse *resp);

#ifdef __cplusplus
}
#endif

#endif /* MY_IME_CLIENT_H */
