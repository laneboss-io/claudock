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

// --- Profile Mutations ---

char *claudock_profile_add_json(const char *request_json);
char *claudock_profile_add_api_key_json(const char *request_json);
char *claudock_profile_add_console_login_json(const char *request_json);
char *claudock_profile_add_endpoint_json(const char *request_json);
char *claudock_profile_add_vertex_json(const char *request_json);
char *claudock_profile_add_codex_json(const char *request_json);
char *claudock_profile_rename_json(const char *request_json);
char *claudock_profile_remove_json(const char *request_json);
char *claudock_profile_set_endpoint_json(const char *request_json);
char *claudock_profile_set_auth_kind_json(const char *request_json);
char *claudock_profile_import_shell_json(const char *home);

// --- Secrets & Keychain Inventory ---

char *claudock_api_key_status_json(const char *request_json);
char *claudock_api_key_save_json(const char *request_json);
char *claudock_api_key_delete_json(const char *request_json);
char *claudock_endpoint_key_status_json(const char *request_json);
char *claudock_endpoint_key_save_json(const char *request_json);
char *claudock_endpoint_key_delete_json(const char *request_json);
char *claudock_console_login_status_json(const char *request_json);
char *claudock_mint_token_status_json(const char *request_json);
char *claudock_mint_token_import_json(const char *request_json);
char *claudock_mint_token_delete_json(const char *request_json);
char *claudock_profile_keychain_lookup_json(const char *request_json);

// --- Credit Ledger ---

char *claudock_credit_status_json(const char *request_json);
char *claudock_credit_set_balance_json(const char *request_json);

// --- Shell Integration ---

char *claudock_shell_status_json(const char *home);
char *claudock_shell_enable_json(const char *request_json);
char *claudock_shell_disable_json(const char *home);
char *claudock_shell_upgrade_if_enabled_json(const char *home);

// --- Inference Token Policy ---

char *claudock_require_token_status_json(const char *home);
char *claudock_require_token_set_json(const char *request_json);

// --- Launch & Executable Resolution ---

/// Finds the Claude Code executable using custom preference, ~/.local/bin, PATH, and standard paths.
/// `request_json`: {"home": "...", "pathEnv"?: "...", "customPath"?: "..."}
/// Returns JSON envelope: {"ok": {"path": "..." | null}} or {"err": {"code": ..., "message": ...}}.
char *claudock_claude_executable_json(const char *request_json);

/// Builds a macOS Terminal `.command` launch script for GUI launches.
/// `request_json`: {"profile": <Profile>, "executable": "...", "arguments": [...], "workingDirectory": "..."}
/// Returns JSON envelope: {"ok": "<zsh script>"} or {"err": {"code": ..., "message": ...}}.
char *claudock_launch_script_json(const char *request_json);

#ifdef __cplusplus
}
#endif

#endif /* CLAUDOCK_FFI_H */
