# Sequel b1928bab transfers a libc buffer into an analysis whose destructor
# releases only arena allocations. Stage a private copy until the pin changes.
file(READ "${sequel_SOURCE_DIR}/lib/analysis/core.c" _core)
string(FIND "${_core}" "sequel_analysis_format_sanitized(safe.p" _format)
string(FIND "${_core}" "out->formatted = formatted_result.data;" _end)
if(_format LESS 0 OR _end LESS _format)
  message(FATAL_ERROR "Recheck Sequel formatter ownership after updating the dependency")
endif()
string(SUBSTRING "${_core}" 0 ${_format} _prefix)
string(SUBSTRING "${_core}" ${_end} -1 _suffix)
# Limits and cancellation can longjmp past the ordinary document destructors.
# Keep non-arena temporaries reachable across the checkpoint.
string(REPLACE "analysis_token_t *tokens = NULL;" [=[pending_syntax = syntax;
    pending_query = query;
    analysis_token_t *tokens = NULL;]=] _prefix "${_prefix}")
string(REPLACE "    free(tokens);" [=[    pending_query = NULL;
    pending_syntax = NULL;
    free(tokens);]=] _suffix "${_suffix}")
string(REPLACE "if (sequel_checkpoint(call)) {" [=[
sequel_syntax_document_t *volatile pending_syntax = NULL;
  sequel_query_document_t *volatile pending_query = NULL;
  char *volatile pending_format = NULL;
  if (sequel_checkpoint(call)) {
    sequel_text_result_t temporary = {.data = pending_format};
    sequel_text_result_free(&temporary);
    sequel_query_document_free(pending_query);
    sequel_syntax_document_free(pending_syntax);
]=] _prefix "${_prefix}")
set(_copy [=[sequel_analysis_format_sanitized(safe.p, safe.n, o.dialect, &formatted_result) == SEQUEL_OK) {
            pending_format = formatted_result.data;
            sequel_analysis_charge(&a, 1);
            if (safe.n == sizeof("SELECT ?") - 1 && !memcmp(safe.p, "SELECT ?", safe.n)) {
              sequel_text_result_free(&formatted_result);
              formatted_result.data = safe.p;
              formatted_result.length = safe.n;
            } else {
              size_t length = formatted_result.length;
              char *owned = sequel_alloc(length + 1);
              if (length)
                memcpy(owned, formatted_result.data, length);
              owned[length] = 0;
              sequel_text_result_free(&formatted_result);
              formatted_result.data = owned;
              formatted_result.length = length;
            }
            pending_format = NULL;
            ]=])
set(_patched "${CMAKE_CURRENT_BINARY_DIR}/sequel_analysis_core.c")
file(CONFIGURE OUTPUT "${_patched}" CONTENT "${_prefix}${_copy}${_suffix}" @ONLY)
get_target_property(_sources sequel SOURCES)
list(FILTER _sources EXCLUDE REGEX "(^|/)lib/analysis/core[.]c$")
set_property(TARGET sequel PROPERTY SOURCES "${_sources}")
target_sources(sequel PRIVATE "${_patched}")
set_source_files_properties("${_patched}" TARGET_DIRECTORY sequel PROPERTIES
  INCLUDE_DIRECTORIES "${sequel_SOURCE_DIR}/lib/analysis")
