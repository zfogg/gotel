/** @file gotel.h
 * @brief Public Gotel OpenTelemetry lifecycle and instrumentation.
 */
#pragma once
#include <gotel/api.h>

#include <otlp-c/otlp.h>
#ifdef __cplusplus
extern "C" {
#endif

typedef struct gotel_host gotel_host_t;

typedef struct gotel_scope gotel_scope_t;

enum { GOTEL_TRACES = 1, GOTEL_LOGS = 2, GOTEL_METRICS = 4, GOTEL_ALL = 7 };

#define GOTEL_NS_PER_US UINT64_C(1000)
#define GOTEL_NS_PER_MS UINT64_C(1000000)
#define GOTEL_NS_PER_S UINT64_C(1000000000)
#define GOTEL_NS_PER_MIN UINT64_C(60000000000)

#define GOTEL_US_TO_NS(us) ((uint64_t)(us) * GOTEL_NS_PER_US)
#define GOTEL_MS_TO_NS(ms) ((uint64_t)(ms) * GOTEL_NS_PER_MS)
#define GOTEL_S_TO_NS(s) ((uint64_t)(s) * GOTEL_NS_PER_S)
#define GOTEL_MIN_TO_NS(m) ((uint64_t)(m) * GOTEL_NS_PER_MIN)

#define GOTEL_NS_TO_US(ns) ((double)(ns) / (double)GOTEL_NS_PER_US)
#define GOTEL_NS_TO_MS(ns) ((double)(ns) / (double)GOTEL_NS_PER_MS)
#define GOTEL_NS_TO_S(ns) ((double)(ns) / (double)GOTEL_NS_PER_S)

/** Return a monotonic timestamp in nanoseconds suitable for gotel_options_t.monotonic_ns. */
GOTEL_API uint64_t gotel_monotonic_now_ns(void);

/** Return a Unix-epoch wall-clock timestamp in nanoseconds suitable for gotel_options_t.realtime_ns. */
GOTEL_API uint64_t gotel_realtime_now_ns(void);

#define GOTEL_NOW_MONOTONIC_NS() gotel_monotonic_now_ns()
#define GOTEL_NOW_REALTIME_NS() gotel_realtime_now_ns()
#define GOTEL_ELAPSED_NS(start_ns) (gotel_monotonic_now_ns() - (uint64_t)(start_ns))
#define GOTEL_ELAPSED_US(start_ns) GOTEL_NS_TO_US(GOTEL_ELAPSED_NS(start_ns))
#define GOTEL_ELAPSED_MS(start_ns) GOTEL_NS_TO_MS(GOTEL_ELAPSED_NS(start_ns))
#define GOTEL_ELAPSED_S(start_ns) GOTEL_NS_TO_S(GOTEL_ELAPSED_NS(start_ns))

typedef struct {
  const char *name;
  bool realtime;
} gotel_operation_t;

typedef struct {
  const char *name, *unit;
  otlp_metric_type_t type;
  const double *bounds;
  size_t bound_count;
} gotel_metric_t;

typedef struct {
  uint8_t trace_id[16], span_id[8];
  bool valid, sampled, realtime;
} gotel_context_t;

/** Immutable metadata copied by the owning thread before it blocks. Contains no
 * live span pointers; publishing it never ends or mutates the original scope. */
typedef struct {
  gotel_context_t context;
  uint8_t parent_span_id[8];
  uint64_t start_unix_ns;
  char name[224];
} gotel_span_snapshot_t;

/** Optional lock-cycle watchdog, polled by the single tick owner on its own thread.
 * Snapshot must be bounded, nonblocking, and release all application locks before
 * returning. False means unavailable, not healthy. No signal-handler use. */
typedef struct {
  size_t blocked_threads;
  uint64_t wait_ns;
  bool limited;
  gotel_context_t parent; /** Copied context of a blocked operation, or zero for root. */
  gotel_span_snapshot_t parent_snapshot;
} gotel_watchdog_snapshot_t;

typedef struct {
  bool (*snapshot)(void *context, gotel_watchdog_snapshot_t *output);
  void *context;
  /** Runs on the tick owner after snapshot; must also be bounded/nonblocking. */
  void (*decorate)(void *context, gotel_scope_t *scope);
  size_t operation, metric; /** Non-realtime operation and GAUGE catalog indices. */
} gotel_watchdog_options_t;

typedef struct {
  otlp_exporter_opts_t exporter;
  /** NULL uses system roots. A PEM bundle replaces system roots. Verification is always enabled. */
  const char *tls_ca_file;
  unsigned signals;
  double realtime_sample_rate;
  uint32_t realtime_max_per_second;
  uint32_t metrics_interval_ms;
  uint64_t (*monotonic_ns)(void);
  uint64_t (*realtime_ns)(void);
  const gotel_operation_t *operations;
  size_t operation_count;
  const gotel_metric_t *metrics;
  size_t metric_count;
  /** Structured exporter events may run on producer or exporter threads.
   * Callbacks must be thread-safe and must not reenter the exporter. */
  otlp_event_fn exporter_event;
  void *exporter_event_context;
  /** Resource detection matches otelhost: host, OS, process and SDK identity.
   * Explicit exporter.resource_attributes override detected scalar attributes.
   * argv is copied at create; NULL discovers native process arguments. Supply
   * a redacted argv when command arguments may contain credentials. */
  int argc;
  const char *const *argv;
  bool omit_command_args;
  bool disable_resource_detection;
  /** Set by gotel_options_apply_env; enables signal-specific header overrides. */
  bool use_environment;
  gotel_watchdog_options_t watchdog;
  /** NULL or "http/protobuf" (default), or "grpc" when built with GOTEL_WITH_GRPC.
   * gRPC endpoints are http(s)://host:port, without an HTTP signal path. */
  const char *protocol;
  /** Omit application_name + "." from span names only. NULL application_name
   * uses exporter.service_name. Disabled by default; metrics/scopes are unchanged. */
  bool disable_span_name_prefix;
  const char *application_name;
} gotel_options_t;

/** Options are copied; exporter strings/resources are copied during create.
 * The operation catalog and its names must remain alive until destroy. No internal threads.
 * Stop and join all producers before drain/destroy. Tick/drain: one owner only. */
GOTEL_API otlp_status_t gotel_create(const gotel_options_t *options, gotel_host_t **output);

/** Destroy the host after all producers have stopped and telemetry has drained. */
GOTEL_API void gotel_destroy(gotel_host_t *host);

/** Fixed catalogs bound cardinality. Record is thread-safe and allocates no memory;
 * tick/drain snapshot cumulative values. Counter values must be nonnegative.
 * Catalogs must remain alive until destroy. Histograms require sorted finite bounds. */
GOTEL_API otlp_status_t gotel_metric_record(gotel_host_t *host, size_t metric, double value);

/** Poll the exporter, metrics and watchdog from the single tick owner. */
GOTEL_API otlp_status_t gotel_tick(gotel_host_t *host);

/** Drain pending telemetry from the single tick owner before destruction. */
GOTEL_API otlp_status_t gotel_drain(gotel_host_t *host);

/** Request cancellation of an in-progress exporter drain. */
GOTEL_API otlp_status_t gotel_shutdown(gotel_host_t *host);

/** Set the diagnostic logging callback and its context. */
GOTEL_API void gotel_set_logger(gotel_host_t *host, otlp_log_fn logger, void *context);

/** Copy the current exporter statistics into stats. */
GOTEL_API otlp_status_t gotel_stats(gotel_host_t *host, otlp_exporter_stats_t *stats);

/** Parse the selected telemetry signal names into a signal bitmask. */
GOTEL_API otlp_status_t gotel_parse_signals(const char *text, unsigned *signals);

typedef struct {
  otlp_env_storage_t exporter;
  otlp_resource_attr_t resources[64];
} gotel_env_storage_t;

/** Apply standard OTEL environment variables over caller defaults. Storage must
 * live through gotel_create; create copies exporter strings and resources.
 * A base URL keeps its path prefix and gains `/v1/<signal>`. Apply explicit
 * application overrides after this call. Empty environment values are unset. */
GOTEL_API otlp_status_t gotel_options_apply_env(gotel_options_t *options, gotel_env_storage_t *storage,
                                                const char *default_base_endpoint);

/** Set the base endpoint using caller-owned environment storage. */
GOTEL_API otlp_status_t gotel_options_set_endpoint(gotel_options_t *options, gotel_env_storage_t *storage,
                                                   const char *base_endpoint);

typedef struct gotel_scope {
  gotel_host_t *host;
  otlp_span_t *span;
  gotel_context_t context;
  struct gotel_scope *previous;
  uint64_t started_ns;
  uint64_t started_unix_ns;
  uint8_t parent_span_id[8];
  size_t operation;
  bool active, attached, failed;
} gotel_scope_t;

/** An explicit parent can cross a queue/thread boundary by value. NULL inherits
 * the current thread scope. Realtime roots sample independently of CLI spans. */
GOTEL_API void gotel_begin(gotel_host_t *host, gotel_scope_t *scope, size_t operation, const gotel_context_t *parent);

typedef enum { GOTEL_PARENT_INHERIT, GOTEL_PARENT_INDEPENDENT, GOTEL_PARENT_BOUNDED } gotel_parent_mode_t;

/** Pure copied-context policy: INDEPENDENT returns an invalid root; BOUNDED
 * marks a valid parent realtime so every nested stage shares its one decision;
 * INHERIT returns the parent unchanged. No allocations, locks, or live pointers. */
GOTEL_API gotel_context_t gotel_operation_parent(gotel_context_t parent, gotel_parent_mode_t mode);

/** Start a non-realtime retained observation. Sampled parents are inherited.
 * Dropped parents create bounded independent roots with explicit link metadata;
 * the original dropped scope is never mutated. Returns false if capped/invalid.
 * Cap is realtime_max_per_second, or 10/s when it is zero. Call gotel_end when
 * true. This is for errors discovered after head sampling, not retroactive sampling. */
GOTEL_API bool gotel_begin_retained(gotel_host_t *host, gotel_scope_t *scope, size_t operation,
                                    const gotel_context_t *parent);

typedef enum {
  GOTEL_OUTCOME_SUCCESS,
  GOTEL_OUTCOME_ERROR,
  GOTEL_OUTCOME_CANCELLED,
  GOTEL_OUTCOME_DEFERRED
} gotel_outcome_t;

/** Set explicit completion without retaining error messages. ERROR updates
 * error metrics/status; cancellation and deferred work do not count as failures. */
GOTEL_API void gotel_outcome(gotel_scope_t *scope, gotel_outcome_t outcome, const char *error_type);

/** Finish a scope and restore the previous thread-local scope. */
GOTEL_API void gotel_end(gotel_scope_t *scope);

/** Return elapsed monotonic nanoseconds since scope started, or 0 if inactive. */
GOTEL_API uint64_t gotel_scope_elapsed_ns(const gotel_scope_t *scope);

#define GOTEL_SCOPE_ELAPSED_NS(scope) gotel_scope_elapsed_ns(scope)
#define GOTEL_SCOPE_ELAPSED_MS(scope) GOTEL_NS_TO_MS(gotel_scope_elapsed_ns(scope))
#define GOTEL_SCOPE_ELAPSED_S(scope) GOTEL_NS_TO_S(gotel_scope_elapsed_ns(scope))

/** Cancel a scope without submitting its span to the exporter. */
GOTEL_API void gotel_cancel(gotel_scope_t *scope);

/** Mark the current thread scope as failed. */
GOTEL_API void gotel_current_error(const char *type, const char *message);

/** Mark the supplied scope as failed with an error type and message. */
GOTEL_API void gotel_error(gotel_scope_t *scope, const char *type, const char *message);

/** Copy the current thread scope context, or an invalid context if absent. */
GOTEL_API gotel_context_t gotel_current_context(void);

/** Copy the current thread scope metadata for later partial publication. */
GOTEL_API gotel_span_snapshot_t gotel_current_span_snapshot(void);

/** Publishes an explicitly marked partial observation with the original IDs and
 * observation time as its end. A later normal completion may update that span.
 * No attributes are read from the live span on another thread. */
GOTEL_API otlp_status_t gotel_publish_span_snapshot(gotel_host_t *host, const gotel_span_snapshot_t *snapshot);

/** Owned, sanitized CLI metadata. Initialize a zeroed value, reuse argc/argv in
 * gotel_options_t, then attach it to the command scope. Both destinations copy
 * their values, so destroy after host creation and span attachment. Only the
 * supplied application/command names and long-option names are retained;
 * option values, short flags and arbitrary positionals become [REDACTED]. */
typedef struct {
  int argc;
  const char **argv;
  const char *application_name, *command_name;
} gotel_command_args_t;

/** Initialize owned command metadata with the default sanitization policy. */
GOTEL_API otlp_status_t gotel_command_args_init(gotel_command_args_t *args, const char *application_name,
                                                const char *command_name, int argc, const char *const *argv);

/** The default initializer sanitizes. With sanitize=false, init_ex copies argv
 * verbatim, including the executable path and option values. */
GOTEL_API otlp_status_t gotel_command_args_init_ex(gotel_command_args_t *args, const char *application_name,
                                                   const char *command_name, int argc, const char *const *argv,
                                                   bool sanitize);

typedef enum {
  GOTEL_COMMAND_REDACT_NONE,
  GOTEL_COMMAND_REDACT_SELECTED,
  GOTEL_COMMAND_REDACT_ALL
} gotel_command_redaction_t;

typedef enum {
  GOTEL_COMMAND_VALUE_NONE,
  GOTEL_COMMAND_VALUE_REQUIRED,
  GOTEL_COMMAND_VALUE_OPTIONAL
} gotel_command_value_t;

typedef enum { GOTEL_COMMAND_REDACT, GOTEL_COMMAND_REMOVE } gotel_command_action_t;

typedef struct {
  const char *flag; /** Exact spelling, e.g. --password or -K. */
  gotel_command_value_t value;
  gotel_command_action_t action;
} gotel_command_rule_t;

typedef struct {
  gotel_command_redaction_t mode;
  const gotel_command_rule_t *rules;
  size_t rule_count;
  /** Exact argument values to redact, including application-specific positionals.
   * Ignored in NONE mode. Does not match substrings or values inside flags. */
  const char *const *sensitive_values;
  size_t sensitive_value_count;
} gotel_command_policy_t;

/** REMOVE rules always apply, even in NONE mode. SELECTED redacts only matching
 * rules; ALL also hides arbitrary values and positionals. Required values consume
 * the next argument even if it starts with '-'. Optional separate values consume
 * only a following non-option. -- ends flag processing. Attached short values
 * (-Ksecret) and long assignments (--key=secret) are supported. Sensitive short
 * options within clusters match conservatively; removal drops the whole token. */
GOTEL_API otlp_status_t gotel_command_args_init_policy(gotel_command_args_t *args, const char *application_name,
                                                       const char *command_name, int argc, const char *const *argv,
                                                       const gotel_command_policy_t *policy);

/** Release the owned command metadata. */
GOTEL_API void gotel_command_args_destroy(gotel_command_args_t *args);

/** Copy command metadata onto the command scope. */
GOTEL_API otlp_status_t gotel_command_args_set_span(gotel_scope_t *scope, const gotel_command_args_t *args);

/** Set a string attribute on the scope. */
GOTEL_API void gotel_attr_string(gotel_scope_t *scope, const char *key, const char *value);

/** Set an integer attribute on the scope. */
GOTEL_API void gotel_attr_int(gotel_scope_t *scope, const char *key, int64_t value);

/** Set a floating-point attribute on the scope. */
GOTEL_API void gotel_attr_double(gotel_scope_t *scope, const char *key, double value);

/** Set a boolean attribute on the scope. */
GOTEL_API void gotel_attr_bool(gotel_scope_t *scope, const char *key, bool value);

/** Explicit source metadata is available to adapters that already capture the
 * original call site. The old six-argument symbol remains for existing binaries. */
GOTEL_API void gotel_log_at(gotel_host_t *host, otlp_severity_t severity, const char *body, const char *file, int line,
                            const char *function);

/** Emit a log with an explicit source location; see gotel_log_at. */
GOTEL_API void gotel_log(gotel_host_t *host, otlp_severity_t severity, const char *body, const char *file, int line,
                         const char *function);

/** Three arguments capture the call site in development builds. The legacy
 * six-argument form accepts an existing location. Optimized builds omit both
 * forms' source locations so __FILE__ paths are not embedded by these calls.
 * Define GOTEL_LOG_SOURCE_ENABLED explicitly to override the NDEBUG default. */
#ifndef GOTEL_LOG_SOURCE_ENABLED
#ifdef NDEBUG
#define GOTEL_LOG_SOURCE_ENABLED 0
#else
#define GOTEL_LOG_SOURCE_ENABLED 1
#endif
#endif

#if GOTEL_LOG_SOURCE_ENABLED
#define GOTEL_LOG_AUTO(host, severity, body) gotel_log_at((host), (severity), (body), __FILE__, __LINE__, __func__)
#define GOTEL_LOG_EXPLICIT(host, severity, body, file, line, function)                                                 \
  gotel_log_at((host), (severity), (body), (file), (line), (function))
#else
#define GOTEL_LOG_AUTO(host, severity, body) gotel_log_at((host), (severity), (body), NULL, 0, NULL)
#define GOTEL_LOG_EXPLICIT(host, severity, body, file, line, function)                                                 \
  gotel_log_at((host), (severity), (body), NULL, 0, NULL)
#endif
#define GOTEL_LOG_DISPATCH(_1, _2, _3, _4, _5, _6, selected, ...) selected
#define gotel_log(...)                                                                                                 \
  GOTEL_LOG_DISPATCH(__VA_ARGS__, GOTEL_LOG_EXPLICIT, GOTEL_LOG_INVALID, GOTEL_LOG_INVALID, GOTEL_LOG_AUTO)            \
  (__VA_ARGS__)

/** Safe bounded HTTP naming. Returns overflow rather than truncating identities.
 * Client URL excludes userinfo/query/fragment and normalizes common ID segments.
 * Server target is a caller-supplied route template, never a raw request path. */
GOTEL_API otlp_status_t gotel_http_name(char *output, size_t capacity, const char *prefix, bool server,
                                        const char *method, const char *target);

/** Attach HTTP method and response status attributes. */
GOTEL_API void gotel_http_attributes(gotel_scope_t *scope, const char *method, int status);

#ifdef GOTEL_WITH_SQLITE
#if 0 /* SQLite declarations moved to gotel/sqlite.h. */

/** A view of a caller-owned catalog. get writes one descriptor at index and
 * returns true on success. The descriptor's strings and context must remain
 * valid until the SQLite attachment is detached or the connection is closed. */
typedef bool (*gotel_query_get_fn)(const void *context, size_t index, gotel_query_t *out);
typedef struct {
  const void *context;
  size_t count;
  gotel_query_get_fn get;
} gotel_query_catalog_t;

typedef struct gotel_sqlite gotel_sqlite_t;

typedef struct {
  const char *namespace_name;
  sequel_metadata_options_t sql;
  /** Optional unified-analysis policy, copied during attach. NULL preserves
   * legacy text/format policy and omits maps/bind descriptors. Non-NULL enables
   * caller-selected budgets, maps, descriptors and cancellation. SQLite dialect
   * is always forced. Legacy omit_query_text remains a privacy floor; a nonzero
   * legacy text limit further bounds the analysis text limit. Callback/context
   * pointers remain caller-owned and must live until detach/close; the options
   * struct itself need only live through attach. Analysis failure never changes
   * a driver's return code. No expanded SQL or bind values are read. */
  const sequel_analysis_options_t *analysis;
} gotel_sqlite_options_t;

/** Explicitly owns sqlite3_trace_v2's single callback slot. Attach once before
 * use; detach after statements finish and before close/host destruction.
 * Queries/prefix must remain alive through detach. Close automatically detaches.
 * No expanded SQL is read. */
GOTEL_API otlp_status_t gotel_sqlite_attach(gotel_host_t *host, sqlite3 *db, const char *prefix, const gotel_query_t *queries,
                                  size_t count, gotel_sqlite_t **out);

/** Options are copied; namespace_name has the same lifetime as prefix/queries.
 * The adapter always uses SQLite quoting; other SQL consumers use sql.h. */
GOTEL_API otlp_status_t gotel_sqlite_attach_with_options(gotel_host_t *host, sqlite3 *db, const char *prefix,
                                               const gotel_query_t *queries, size_t count,
                                               const gotel_sqlite_options_t *options, gotel_sqlite_t **out);

/** Attach using a catalog accessor. The catalog value is copied; its context
 * and strings remain caller-owned. Empty catalogs may use a NULL accessor. */
GOTEL_API otlp_status_t gotel_sqlite_attach_catalog_with_options(gotel_host_t *host, sqlite3 *db, const char *prefix,
                                                       const gotel_query_catalog_t *catalog,
                                                       const gotel_sqlite_options_t *options, gotel_sqlite_t **out);

/** Release the SQLite trace attachment after its statements finish. */
GOTEL_API void gotel_sqlite_detach(gotel_sqlite_t *attachment);

/** Prepare with attached naming/privacy options. Success emits no prepare span:
 * only PROFILE traces execution. Failure records safe SQL metadata and code,
 * never sqlite3_errmsg. NULL attachment returns SQLITE_MISUSE. */
GOTEL_API int gotel_sqlite_prepare(gotel_sqlite_t *attachment, const char *sql, sqlite3_stmt **statement);

/** sqlite3_prepare_v2-compatible byte bound and tail semantics. */
GOTEL_API int gotel_sqlite_prepare_v2(gotel_sqlite_t *attachment, const char *sql, int bytes, sqlite3_stmt **statement,
                            const char **tail);

/** sqlite3_prepare_v3-compatible flags, byte bound and tail semantics. */
GOTEL_API int gotel_sqlite_prepare_v3(gotel_sqlite_t *attachment, const char *sql, int bytes, unsigned flags,
                            sqlite3_stmt **statement, const char **tail);

/** Look up the connection attachment; unattached connections call SQLite directly.
 * Caller must serialize attach/detach/close with use of that connection, as with
 * the attachment APIs. Lookup allocates no memory. CLOSE removes the attachment.
 * This wrapper leaves sqlite3_trace_v2's existing callback untouched. */
GOTEL_API int gotel_sqlite_prepare_db(sqlite3 *db, const char *sql, sqlite3_stmt **statement);

/** Find the matching query in the caller-owned catalog, or return NULL. */
GOTEL_API const gotel_query_t *gotel_query_find(const gotel_query_t *queries, size_t count, const char *sql);

#endif
#endif
#ifdef __cplusplus
}
#endif
