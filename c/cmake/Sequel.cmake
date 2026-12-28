# Limits and cancellation can longjmp past the ordinary document destructors.
# Keep non-arena temporaries reachable across the checkpoint.
file(READ "${sequel_SOURCE_DIR}/lib/analysis/core.c" _core)
string(FIND "${_core}" "if (sequel_analysis_format_sanitized(safe.p, safe.n, o.dialect, &formatted_result) == SEQUEL_OK) {" _format)
string(FIND "${_core}" "          sequel_text_result_free(&formatted_result);" _free_format)
if(_format LESS 0 OR _free_format LESS _format)
  message(FATAL_ERROR "Recheck Sequel checkpoint cleanup anchors after updating the dependency")
endif()
string(REPLACE "analysis_token_t *tokens = NULL;" [=[pending_syntax = syntax;
    pending_query = query;
    analysis_token_t *tokens = NULL;]=] _core "${_core}")
string(REPLACE "    free(tokens);" [=[    pending_query = NULL;
    pending_syntax = NULL;
    free(tokens);]=] _core "${_core}")
string(REPLACE "if (sequel_checkpoint(call)) {" [=[
sequel_syntax_document_t *volatile pending_syntax = NULL;
  sequel_query_document_t *volatile pending_query = NULL;
  char *volatile pending_format = NULL;
  if (sequel_checkpoint(call)) {
    sequel_text_result_t temporary = {.data = pending_format};
    sequel_text_result_free(&temporary);
    sequel_query_document_free(pending_query);
    sequel_syntax_document_free(pending_syntax);
]=] _core "${_core}")
string(REPLACE "if (sequel_analysis_format_sanitized(safe.p, safe.n, o.dialect, &formatted_result) == SEQUEL_OK) {" [=[if (sequel_analysis_format_sanitized(safe.p, safe.n, o.dialect, &formatted_result) == SEQUEL_OK) {
            pending_format = formatted_result.data;]=] _core "${_core}")
string(REPLACE "          sequel_text_result_free(&formatted_result);" [=[          pending_format = NULL;
          sequel_text_result_free(&formatted_result);]=] _core "${_core}")
set(_patched "${CMAKE_CURRENT_BINARY_DIR}/sequel_analysis_core.c")
file(CONFIGURE OUTPUT "${_patched}" CONTENT "${_core}" @ONLY)
get_target_property(_sources sequel SOURCES)
list(FILTER _sources EXCLUDE REGEX "(^|/)lib/analysis/core[.]c$")
set_property(TARGET sequel PROPERTY SOURCES "${_sources}")
target_sources(sequel PRIVATE "${_patched}")
set_source_files_properties("${_patched}" TARGET_DIRECTORY sequel PROPERTIES
  INCLUDE_DIRECTORIES "${sequel_SOURCE_DIR}/lib/analysis")
