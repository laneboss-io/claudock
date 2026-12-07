#ifndef CLAUDOCK_FFI_H
#define CLAUDOCK_FFI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// Returns the C-ABI version implemented by libclaudock_ffi.
uint32_t claudock_abi_version(void);

/// Frees a NUL-terminated UTF-8 string returned by any claudock_*_json function.
/// Safe to call with NULL.
void claudock_string_free(char *ptr);

/// Derives Claude Code's Keychain service name for (command, config_dir).
/// Returns JSON envelope: {"ok": "Claude Code-credentials..."} or {"err": {"code": ..., "message": ...}}.
char *claudock_service_name_json(const char *command, const char *config_dir);

/// Lists profiles from `profiles.json` and optional `codex-profiles.json` under `home`.
/// Returns JSON envelope: {"ok": [<Profile>, ...]} or {"err": {"code": ..., "message": ...}}.
char *claudock_list_profiles_json(const char *home);

/// Reads `usage-cache.json` under `home`, filtering future readings and expired cooldowns at `now_unix_ms`.
/// Returns JSON envelope: {"ok": {"version": 1, "profiles": {...}}} or {"err": {"code": ..., "message": ...}}.
char *claudock_read_usage_cache_json(const char *home, int64_t now_unix_ms);

/// Runs a coordinated usage fetch pass against the shared cache and lock.
/// `request_json`: {"home": "...", "command"?: "...", "configDirectory"?: "...", "renew"?: false, "max_age_secs"?: 180, "lock_wait_secs"?: 30}
/// Returns JSON envelope: {"ok": {"profiles": [...]}} or {"err": {"code": ..., "message": ...}}.
char *claudock_fetch_usage_pass_json(const char *request_json);

#ifdef __cplusplus
}
#endif

#endif /* CLAUDOCK_FFI_H */
