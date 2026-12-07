/** @file sql.h
 * @brief Public Gotel SQL span attributes.
 */
#pragma once
#include <gotel/api.h>

#include <otlp-c/otlp.h>
#include <sequel.h>
#ifdef __cplusplus
extern "C" {
#endif

/** Analyze original SQL into db.query.diagnostics, independently of query-text
 * suppression. Clean SQL emits an empty array; issues are JSON string array
 * entries containing source ranges and explanations, never SQL or bind values.
 * Call after gotel_sql_attributes, which initializes an empty diagnostics array
 * because processed or truncated text cannot describe the original SQL. */
GOTEL_API void gotel_sql_diagnostics(otlp_span_t *span, const char *sql, sequel_dialect_t dialect);

/** Attach inspected SQL metadata and initialize an empty diagnostics array. */
GOTEL_API void gotel_sql_attributes(otlp_span_t *span, const sequel_metadata_t *metadata, const char *system,
                          const char *namespace_name, size_t bind_count);

/** Preserve a custom collection byte limit when formatting expands SQL.
 * Zero uses SEQUEL_TEXT_MAX. */
GOTEL_API void gotel_sql_attributes_with_limit(otlp_span_t *span, const sequel_metadata_t *metadata, const char *system,
                                     const char *namespace_name, size_t bind_count, size_t max_text_bytes);

/** Attach unified analysis, canonical diagnostics, versioned fingerprint and
 * explicit query-text omission status. Numeric maps are a versioned JSON envelope
 * capped at 16 KiB; oversized maps set source_map_omitted. Bind descriptors are
 * emitted only when the caller requested them in sequel_analysis_options_t, and
 * contain no parameter names, types or values. The result remains caller-owned. */
GOTEL_API void gotel_sql_analysis_attributes(otlp_span_t *span, const sequel_analysis_t *analysis, const char *system,
                                   const char *namespace_name, size_t bind_count);

/** Preserve a custom query-text collection limit when formatting expands text.
 * Zero selects SEQUEL_TEXT_MAX. @see gotel_sql_analysis_attributes */
GOTEL_API void gotel_sql_analysis_attributes_with_limit(otlp_span_t *span, const sequel_analysis_t *analysis, const char *system,
                                              const char *namespace_name, size_t bind_count, size_t max_text_bytes);

#ifdef __cplusplus
}
#endif
