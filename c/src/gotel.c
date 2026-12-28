#if !defined(_WIN32) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif
#include "internal.h"
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#endif

uint64_t gotel_monotonic_now_ns(void) {
#ifdef _WIN32
  static LARGE_INTEGER freq = {0};
  if (!freq.QuadPart)
    QueryPerformanceFrequency(&freq);
  LARGE_INTEGER counter = {0};
  QueryPerformanceCounter(&counter);
  if (!freq.QuadPart)
    return 0;
  uint64_t ticks = (uint64_t)counter.QuadPart;
  uint64_t hz = (uint64_t)freq.QuadPart;
  return (ticks / hz) * GOTEL_NS_PER_S + ((ticks % hz) * GOTEL_NS_PER_S) / hz;
#else
  struct timespec ts = {0};
  if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
    return 0;
  return (uint64_t)ts.tv_sec * GOTEL_NS_PER_S + (uint64_t)ts.tv_nsec;
#endif
}

uint64_t gotel_realtime_now_ns(void) {
  struct timespec ts = {0};
  if (timespec_get(&ts, TIME_UTC) != TIME_UTC)
    return 0;
  return (uint64_t)ts.tv_sec * GOTEL_NS_PER_S + (uint64_t)ts.tv_nsec;
}

uint64_t gotel_scope_elapsed_ns(const gotel_scope_t *scope) {
  if (!scope || !scope->active || !scope->host || !scope->host->options.monotonic_ns)
    return 0;
  uint64_t now = scope->host->options.monotonic_ns();
  return now >= scope->started_ns ? now - scope->started_ns : 0;
}
static _Thread_local gotel_scope_t *current;
static bool power_of_two(size_t n) { return n && !(n & (n - 1)); }
otlp_status_t gotel_parse_signals(const char *text, unsigned *signals) {
  if (!text || !signals)
    return OTLP_ERR_NULL;
  unsigned value = 0;
  if (!strcmp(text, "none")) {
    *signals = 0;
    return OTLP_OK;
  }
  while (*text) {
    size_t n = strcspn(text, ",");
    unsigned bit = n == 6 && !memcmp(text, "traces", 6)    ? GOTEL_TRACES
                   : n == 4 && !memcmp(text, "logs", 4)    ? GOTEL_LOGS
                   : n == 7 && !memcmp(text, "metrics", 7) ? GOTEL_METRICS
                                                           : 0;
    if (!bit || (value & bit))
      return OTLP_ERR_INVALID_ARGUMENT;
    value |= bit;
    text += n;
    if (*text && !*++text)
      return OTLP_ERR_INVALID_ARGUMENT;
  }
  if (!value)
    return OTLP_ERR_INVALID_ARGUMENT;
  *signals = value;
  return OTLP_OK;
}
otlp_status_t gotel_create(const gotel_options_t *o, gotel_host_t **out) {
  if (!out)
    return OTLP_ERR_NULL;
  *out = NULL;
  if (!o || !o->monotonic_ns || !o->realtime_ns || !o->operations || !o->operation_count ||
      !isfinite(o->realtime_sample_rate) || o->realtime_sample_rate < 0 || o->realtime_sample_rate > 1 ||
      (o->signals & ~GOTEL_ALL) || (o->exporter.queue_capacity && !power_of_two(o->exporter.queue_capacity)))
    return OTLP_ERR_INVALID_ARGUMENT;
  for (size_t i = 0; i < o->operation_count; ++i)
    if (!o->operations[i].name || !*o->operations[i].name || strlen(o->operations[i].name) > 220)
      return OTLP_ERR_INVALID_ARGUMENT;
  if ((!o->metrics && o->metric_count) || o->metric_count > SIZE_MAX - o->operation_count)
    return OTLP_ERR_INVALID_ARGUMENT;
  for (size_t i = 0; i < o->metric_count; ++i) {
    const gotel_metric_t *m = &o->metrics[i];
    if (!m->name || !*m->name || strlen(m->name) > 220 || m->type < OTLP_METRIC_COUNTER ||
        m->type > OTLP_METRIC_HISTOGRAM || (!m->bounds && m->bound_count))
      return OTLP_ERR_INVALID_ARGUMENT;
    for (size_t j = 0; j < m->bound_count; ++j)
      if (!isfinite(m->bounds[j]) || (j && m->bounds[j] <= m->bounds[j - 1]))
        return OTLP_ERR_INVALID_ARGUMENT;
    for (size_t j = 0; j < i; ++j)
      if (!strcmp(m->name, o->metrics[j].name))
        return OTLP_ERR_INVALID_ARGUMENT;
  }
  if (o->watchdog.snapshot &&
      (o->watchdog.operation >= o->operation_count || o->watchdog.metric >= o->metric_count ||
       o->operations[o->watchdog.operation].realtime || o->metrics[o->watchdog.metric].type != OTLP_METRIC_GAUGE))
    return OTLP_ERR_INVALID_ARGUMENT;
  gotel_host_t *h = calloc(1, sizeof(*h));
  if (!h)
    return OTLP_ERR_NOMEM;
  h->options = *o;
  const char *application = o->application_name ? o->application_name : o->exporter.service_name;
  if (o->disable_span_name_prefix && application) {
    if (strlen(application) >= sizeof(h->application_name)) {
      free(h);
      return OTLP_ERR_INVALID_ARGUMENT;
    }
    snprintf(h->application_name, sizeof(h->application_name), "%s", application);
    size_t n = strlen(h->application_name);
    while (n && h->application_name[n - 1] == '.')
      h->application_name[--n] = 0;
  }
  /* Build roots once per host, before requests can borrow them. HTTP-only hosts
   * may run on minimal systems without a CA store. Explicit invalid bundles fail. */
  otlp_status_t tls_status = gotel_tls_store_create(o->tls_ca_file, &h->tls);
  if (tls_status != OTLP_OK && o->tls_ca_file && *o->tls_ca_file) {
    free(h);
    return tls_status;
  }
  h->measurements = calloc(o->operation_count, sizeof(*h->measurements));
  h->exporter = otlp_exporter_create(&o->exporter);
  h->tracer = otlp_tracer_create(o->exporter.service_name, "c", GOTEL_VERSION);
  if (!h->measurements || !h->exporter || !h->tracer) {
    gotel_destroy(h);
    return OTLP_ERR_NOMEM;
  }
  otlp_status_t protocol_status = gotel_protocol_configure(h);
  if (protocol_status != OTLP_OK) {
    gotel_destroy(h);
    return protocol_status;
  }
  otlp_status_t header_status = gotel_signal_headers(h);
  if (header_status != OTLP_OK) {
    gotel_destroy(h);
    return header_status;
  }
  otlp_status_t resource_status = gotel_resource_detect(h);
  if (resource_status != OTLP_OK) {
    gotel_destroy(h);
    return resource_status;
  }
  h->instrument_count = o->operation_count + o->metric_count;
  h->instruments = calloc(h->instrument_count, sizeof(*h->instruments));
  if (!h->instruments) {
    gotel_destroy(h);
    return OTLP_ERR_NOMEM;
  }
  static const double seconds[] = {.0001, .0005, .001, .0025, .005, .01, .025, .05, .1, .25, .5, 1, 2.5, 5, 10};
  for (size_t i = 0; i < h->instrument_count; ++i) {
    gotel_instrument_t *instrument = &h->instruments[i];
    atomic_flag_clear(&instrument->lock);
    if (i < o->operation_count) {
      char name[256];
      snprintf(name, sizeof(name), "%s.duration", o->operations[i].name);
      instrument->value =
          otlp_metric_create(OTLP_METRIC_HISTOGRAM, name, "s", NULL, seconds, sizeof(seconds) / sizeof(seconds[0]));
    } else {
      const gotel_metric_t *m = &o->metrics[i - o->operation_count];
      instrument->value = otlp_metric_create(m->type, m->name, m->unit, NULL, m->bounds, m->bound_count);
    }
    if (!instrument->value) {
      gotel_destroy(h);
      return OTLP_ERR_NOMEM;
    }
    otlp_metric_set_start_time(instrument->value, o->realtime_ns());
  }
  otlp_exporter_set_event_logger(h->exporter, o->exporter_event, o->exporter_event_context);
  atomic_init(&h->sequence, 0);
  atomic_init(&h->rate_window, 0);
  atomic_init(&h->retained_window, 0);
  for (size_t i = 0; i < o->operation_count; ++i) {
    atomic_init(&h->measurements[i].count, 0);
    atomic_init(&h->measurements[i].errors, 0);
    atomic_init(&h->measurements[i].total_ns, 0);
  }
  memset(&h->options.exporter, 0, sizeof(h->options.exporter));
  h->epoch_ns = o->realtime_ns();
  h->last_metrics_ns = o->monotonic_ns();
  *out = h;
  return OTLP_OK;
}
void gotel_destroy(gotel_host_t *h) {
  if (!h)
    return;
  otlp_tracer_free(h->tracer);
  otlp_exporter_free(h->exporter);
  free(h->signal_env);
  if (h->instruments) {
    for (size_t i = 0; i < h->instrument_count; ++i)
      otlp_metric_free(h->instruments[i].value);
    free(h->instruments);
  }
  gotel_tls_store_free(h->tls);
  free(h->measurements);
  free(h);
}
static otlp_status_t record_instrument(gotel_host_t *h, size_t i, double value) {
  gotel_instrument_t *m = &h->instruments[i];
  while (atomic_flag_test_and_set_explicit(&m->lock, memory_order_acquire)) {
  }
  otlp_status_t result = otlp_metric_record(m->value, value);
  if (result == OTLP_OK)
    m->recorded = true;
  atomic_flag_clear_explicit(&m->lock, memory_order_release);
  return result;
}
otlp_status_t gotel_metric_record(gotel_host_t *h, size_t metric, double value) {
  if (!h || metric >= h->options.metric_count || !isfinite(value) ||
      (value < 0 && h->options.metrics[metric].type == OTLP_METRIC_COUNTER))
    return OTLP_ERR_INVALID_ARGUMENT;
  if (!(h->options.signals & GOTEL_METRICS))
    return OTLP_OK;
  return record_instrument(h, h->options.operation_count + metric, value);
}
static bool sample(gotel_host_t *h, uint64_t now) {
  uint64_t x = atomic_fetch_add(&h->sequence, 1) + UINT64_C(0x9e3779b97f4a7c15);
  x = (x ^ (x >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
  x = (x ^ (x >> 27)) * UINT64_C(0x94d049bb133111eb);
  x ^= x >> 31;
  if ((double)(x >> 11) / 9007199254740992.0 >= h->options.realtime_sample_rate)
    return false;
  uint64_t second = (now / UINT64_C(1000000000)) & UINT64_C(0xffffffff);
  uint64_t old = atomic_load(&h->rate_window);
  for (;;) {
    uint64_t used = (old >> 32) == second ? (old & UINT64_C(0xffffffff)) : 0;
    if (h->options.realtime_max_per_second && used >= h->options.realtime_max_per_second)
      return false;
    uint64_t next = (second << 32) | (used + 1);
    if (atomic_compare_exchange_weak(&h->rate_window, &old, next))
      return true;
  }
}
gotel_context_t gotel_current_context(void) { return current ? current->context : (gotel_context_t){0}; }

gotel_context_t gotel_operation_parent(gotel_context_t parent, gotel_parent_mode_t mode) {
  if (mode == GOTEL_PARENT_INDEPENDENT)
    return (gotel_context_t){0};
  if (mode == GOTEL_PARENT_BOUNDED && parent.valid)
    parent.realtime = true;
  return parent;
}

bool gotel_begin_retained(gotel_host_t *h, gotel_scope_t *s, size_t op, const gotel_context_t *explicit_parent) {
  if (!s)
    return false;
  memset(s, 0, sizeof(*s));
  if (!h || op >= h->options.operation_count || h->options.operations[op].realtime)
    return false;
  gotel_context_t parent = explicit_parent ? *explicit_parent : gotel_current_context();
  if (parent.valid && parent.sampled) {
    gotel_begin(h, s, op, &parent);
    return s->active;
  }
  uint64_t second = (h->options.monotonic_ns() / UINT64_C(1000000000)) & UINT64_C(0xffffffff);
  uint64_t old = atomic_load(&h->retained_window);
  uint32_t cap = h->options.realtime_max_per_second ? h->options.realtime_max_per_second : 10;
  for (;;) {
    uint64_t used = (old >> 32) == second ? (old & UINT64_C(0xffffffff)) : 0;
    if (used >= cap)
      return false;
    uint64_t next = (second << 32) | (used + 1);
    if (atomic_compare_exchange_weak(&h->retained_window, &old, next))
      break;
  }
  gotel_context_t root = {0};
  gotel_begin(h, s, op, &root);
  gotel_attr_int(s, "gotel.observation.retained", 1);
  if (parent.valid && s->span) {
    otlp_span_add_link(s->span, parent.trace_id, parent.span_id);
  }
  return s->active;
}

void gotel_outcome(gotel_scope_t *s, gotel_outcome_t result, const char *error_type) {
  if (!s || !s->active)
    return;
  static const char *const names[] = {"success", "error", "cancelled", "deferred"};
  if ((unsigned)result >= sizeof(names) / sizeof(names[0]))
    result = GOTEL_OUTCOME_ERROR;
  s->failed = result == GOTEL_OUTCOME_ERROR;
  gotel_attr_string(s, "operation.outcome", names[result]);
  if (s->span) {
    otlp_span_set_status(s->span, s->failed ? OTLP_STATUS_CODE_ERROR : OTLP_STATUS_CODE_UNSET, "");
    if (s->failed)
      gotel_attr_string(s, "error.type", error_type ? error_type : "unknown");
  }
}
gotel_span_snapshot_t gotel_current_span_snapshot(void) {
  gotel_span_snapshot_t snapshot = {0};
  if (!current || !current->active)
    return snapshot;
  snapshot.context = current->context;
  snapshot.start_unix_ns = current->started_unix_ns;
  memcpy(snapshot.parent_span_id, current->parent_span_id, sizeof(snapshot.parent_span_id));
  snprintf(snapshot.name, sizeof(snapshot.name), "%s", current->host->options.operations[current->operation].name);
  return snapshot;
}
otlp_status_t gotel_publish_span_snapshot(gotel_host_t *h, const gotel_span_snapshot_t *snapshot) {
  if (!h || !snapshot)
    return OTLP_ERR_NULL;
  if (!(h->options.signals & GOTEL_TRACES) || !snapshot->context.valid || !snapshot->context.sampled)
    return OTLP_OK;
  if (!snapshot->name[0] || !memchr(snapshot->name, 0, sizeof(snapshot->name)))
    return OTLP_ERR_INVALID_ARGUMENT;
  otlp_span_t *span = otlp_span_create(gotel_span_name(h, snapshot->name));
  if (!span)
    return OTLP_ERR_NOMEM;
  otlp_status_t status = OTLP_OK;
#define SNAPSHOT_SET(call)                                                                                             \
  do {                                                                                                                 \
    status = (call);                                                                                                   \
    if (status != OTLP_OK)                                                                                             \
      goto done;                                                                                                       \
  } while (0)
  SNAPSHOT_SET(otlp_span_set_trace_id(span, snapshot->context.trace_id));
  SNAPSHOT_SET(otlp_span_set_span_id(span, snapshot->context.span_id));
  static const uint8_t zero[8] = {0};
  if (memcmp(snapshot->parent_span_id, zero, sizeof(zero)))
    SNAPSHOT_SET(otlp_span_set_parent_span_id(span, snapshot->parent_span_id));
  SNAPSHOT_SET(otlp_span_set_start_time(span, snapshot->start_unix_ns));
  uint64_t observed = h->options.realtime_ns();
  SNAPSHOT_SET(otlp_span_set_end_time(span, observed < snapshot->start_unix_ns ? snapshot->start_unix_ns : observed));
  SNAPSHOT_SET(otlp_span_set_attribute_bool(span, "gotel.span.snapshot", true));
  SNAPSHOT_SET(otlp_span_set_attribute_bool(span, "gotel.span.incomplete", true));
  SNAPSHOT_SET(otlp_span_set_attribute_string(span, "gotel.span.snapshot.reason", "thread.deadlock"));
  SNAPSHOT_SET(otlp_span_set_status(span, OTLP_STATUS_CODE_ERROR, "Unfinished operation observed during deadlock"));
  status = gotel_submit_span(h, span);
  span = NULL;
done:
#undef SNAPSHOT_SET
  otlp_span_free(span);
  return status;
}
void gotel_begin(gotel_host_t *h, gotel_scope_t *s, size_t op, const gotel_context_t *explicit_parent) {
  memset(s, 0, sizeof(*s));
  if (!h || op >= h->options.operation_count)
    return;
  s->host = h;
  s->operation = op;
  s->active = true;
  s->started_ns = h->options.monotonic_ns();
  s->started_unix_ns = h->options.realtime_ns();
  s->previous = current;
  s->attached = true;
  gotel_context_t parent = explicit_parent ? *explicit_parent : gotel_current_context();
  bool realtime = h->options.operations[op].realtime;
  bool inherited = parent.valid && (!realtime || parent.realtime);
  if (inherited)
    memcpy(s->parent_span_id, parent.span_id, sizeof(s->parent_span_id));
  bool sampled = inherited ? parent.sampled : (!realtime || sample(h, s->started_ns));
  s->context.valid = true;
  s->context.sampled = sampled;
  s->context.realtime = realtime || (inherited && parent.realtime);
  if (sampled && (h->options.signals & GOTEL_TRACES)) {
    s->span = otlp_tracer_start_span(h->tracer, gotel_span_name(h, h->options.operations[op].name));
    if (s->span) {
      otlp_span_set_attribute_string(s->span, "operation.outcome", "success");
      if (inherited) {
        otlp_span_set_trace_id(s->span, parent.trace_id);
        otlp_span_set_parent_span_id(s->span, parent.span_id);
      }
      otlp_context_t c = otlp_context_from_span(s->span);
      memcpy(s->context.trace_id, c.trace_id, 16);
      memcpy(s->context.span_id, c.span_id, 8);
    }
  }
  current = s;
}
void gotel_emit_span(gotel_host_t *h, otlp_span_t *span) {
  if (!span)
    return;
  otlp_span_mark_end(span);
  gotel_submit_span(h, span);
}
otlp_status_t gotel_submit_span(gotel_host_t *h, otlp_span_t *span) {
  if (!span)
    return OTLP_ERR_NULL;
  if (h->span_observer)
    h->span_observer(h->span_observer_context, h, span);
  otlp_status_t status = otlp_exporter_emit(h->exporter, span);
  otlp_span_free(span);
  return status;
}
void gotel_end(gotel_scope_t *s) {
  if (!s || !s->active)
    return;
  gotel_host_t *h = s->host;
  uint64_t elapsed = h->options.monotonic_ns() - s->started_ns;
  if (h->options.signals & GOTEL_METRICS) {
    gotel_measurement_t *m = &h->measurements[s->operation];
    record_instrument(h, s->operation, GOTEL_NS_TO_S(elapsed));
    atomic_fetch_add(&m->count, 1);
    atomic_fetch_add(&m->total_ns, elapsed);
    if (s->failed)
      atomic_fetch_add(&m->errors, 1);
  }
  if (s->attached && current == s)
    current = s->previous;
  gotel_emit_span(h, s->span);
  s->span = NULL;
  s->active = false;
}
void gotel_cancel(gotel_scope_t *s) {
  if (!s || !s->active)
    return;
  if (s->attached && current == s)
    current = s->previous;
  otlp_span_free(s->span);
  s->span = NULL;
  s->active = false;
}
void gotel_current_error(const char *type, const char *message) { gotel_error(current, type, message); }
void gotel_error(gotel_scope_t *s, const char *type, const char *message) {
  if (!s || !s->active)
    return;
  s->failed = true;
  if (!s->span)
    return;
  gotel_attr_string(s, "operation.outcome", "error");
  otlp_span_set_status(s->span, OTLP_STATUS_CODE_ERROR, message);
  otlp_span_set_attribute_string(s->span, "error.type", type ? type : "unknown");
}
void gotel_attr_string(gotel_scope_t *s, const char *k, const char *v) {
  if (s && s->span && k && v)
    otlp_span_set_attribute_string(s->span, k, v);
}
void gotel_attr_int(gotel_scope_t *s, const char *k, int64_t v) {
  if (s && s->span && k)
    otlp_span_set_attribute_int(s->span, k, v);
}
void gotel_attr_double(gotel_scope_t *s, const char *k, double v) {
  if (s && s->span && k)
    otlp_span_set_attribute_double(s->span, k, v);
}
void gotel_attr_bool(gotel_scope_t *s, const char *k, bool v) {
  if (s && s->span && k)
    otlp_span_set_attribute_bool(s->span, k, v);
}
void gotel_log_at(gotel_host_t *h, otlp_severity_t severity, const char *body, const char *file, int line,
                  const char *function) {
  if (!h || !(h->options.signals & GOTEL_LOGS) || !body)
    return;
  otlp_log_record_t *r = otlp_log_record_create(severity, body);
  if (!r)
    return;
  static const char *const severity_names[] = {"TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"};
  if (severity >= OTLP_SEVERITY_TRACE && severity <= OTLP_SEVERITY_FATAL4)
    otlp_log_record_set_severity_text(r, severity_names[((unsigned)severity - 1) / 4]);
  otlp_log_record_mark_timestamp(r);
  gotel_context_t c = gotel_current_context();
  if (c.valid && c.sampled) {
    otlp_log_record_set_trace_id(r, c.trace_id);
    otlp_log_record_set_span_id(r, c.span_id);
  }
  if (file)
    otlp_log_record_set_attribute_string(r, "code.file.path", file);
  if (function)
    otlp_log_record_set_attribute_string(r, "code.function.name", function);
  if (line > 0)
    otlp_log_record_set_attribute_int(r, "code.line.number", line);
  otlp_exporter_emit_log(h->exporter, r);
  otlp_log_record_free(r);
}
/* Keep the pre-macro symbol available to already-linked applications. */
#undef gotel_log
void gotel_log(gotel_host_t *h, otlp_severity_t severity, const char *body, const char *file, int line,
               const char *function) {
  gotel_log_at(h, severity, body, file, line, function);
}
static void export_metrics(gotel_host_t *h) {
  if (!(h->options.signals & GOTEL_METRICS))
    return;
  for (size_t i = 0; i < h->instrument_count; ++i) {
    gotel_instrument_t *m = &h->instruments[i];
    while (atomic_flag_test_and_set_explicit(&m->lock, memory_order_acquire)) {
    }
    if (m->recorded) {
      otlp_metric_set_time(m->value, h->options.realtime_ns());
      otlp_exporter_emit_metric(h->exporter, m->value);
    }
    atomic_flag_clear_explicit(&m->lock, memory_order_release);
  }
  for (size_t i = 0; i < h->options.operation_count; ++i) {
    gotel_measurement_t *m = &h->measurements[i];
    uint64_t count = atomic_load(&m->count);
    if (!count)
      continue;
    const char *operation = h->options.operations[i].name;
    char count_name[256], error_name[256], duration_name[256];
    snprintf(count_name, sizeof(count_name), "%s.count", operation);
    snprintf(error_name, sizeof(error_name), "%s.errors", operation);
    snprintf(duration_name, sizeof(duration_name), "%s.duration.sum", operation);
    otlp_metric_t *c = otlp_metric_create(OTLP_METRIC_COUNTER, count_name, "{operation}", NULL, NULL, 0);
    otlp_metric_t *e = otlp_metric_create(OTLP_METRIC_COUNTER, error_name, "{error}", NULL, NULL, 0);
    otlp_metric_t *d = otlp_metric_create(OTLP_METRIC_COUNTER, duration_name, "s", NULL, NULL, 0);
    otlp_metric_t *items[] = {c, e, d};
    double values[] = {(double)count, (double)atomic_load(&m->errors), (double)atomic_load(&m->total_ns) / 1e9};
    for (size_t j = 0; j < 3; ++j)
      if (items[j]) {
        otlp_metric_set_attribute_string(items[j], "operation.name", operation);
        otlp_metric_set_start_time(items[j], h->epoch_ns);
        otlp_metric_mark_time(items[j]);
        otlp_metric_record(items[j], values[j]);
        otlp_exporter_emit_metric(h->exporter, items[j]);
        otlp_metric_free(items[j]);
      }
  }
}
static otlp_status_t watchdog_poll(gotel_host_t *h, uint64_t now) {
  const gotel_watchdog_options_t *w = &h->options.watchdog;
  if (!w->snapshot || (h->watchdog_poll_ns && now - h->watchdog_poll_ns < GOTEL_S_TO_NS(1)))
    return OTLP_OK;
  h->watchdog_poll_ns = now;
  gotel_watchdog_snapshot_t snapshot = {0};
  if (!w->snapshot(w->context, &snapshot))
    return OTLP_OK;
  size_t blocked = snapshot.wait_ns >= GOTEL_S_TO_NS(2) ? snapshot.blocked_threads : 0;
  (void)gotel_metric_record(h, w->metric, (double)blocked);
  if (!blocked || (h->watchdog_report_ns && now - h->watchdog_report_ns < GOTEL_S_TO_NS(30)))
    return OTLP_OK;
  h->watchdog_report_ns = now;
  gotel_scope_t scope = {0};
  gotel_begin(h, &scope, w->operation, &snapshot.parent);
  gotel_attr_int(&scope, "thread.deadlock.count", (int64_t)blocked);
  gotel_attr_int(&scope, "thread.deadlock.wait_ns", (int64_t)snapshot.wait_ns);
  gotel_attr_int(&scope, "thread.deadlock.snapshot_limited", snapshot.limited);
  gotel_attr_string(&scope, "thread.deadlock.detector", "mutex_wait_cycle");
  if (w->decorate)
    w->decorate(w->context, &scope);
  gotel_error(&scope, "thread.deadlock", "Mutex wait cycle persisted for at least two seconds");
  gotel_end(&scope);
  if (snapshot.parent_snapshot.context.valid &&
      !memcmp(snapshot.parent.trace_id, snapshot.parent_snapshot.context.trace_id, 16) &&
      !memcmp(snapshot.parent.span_id, snapshot.parent_snapshot.context.span_id, 8))
    return gotel_publish_span_snapshot(h, &snapshot.parent_snapshot);
  return OTLP_OK;
}

otlp_status_t gotel_tick(gotel_host_t *h) {
  if (!h)
    return OTLP_ERR_NULL;
  uint64_t now = h->options.monotonic_ns();
  otlp_status_t watchdog_status = watchdog_poll(h, now);
  if (watchdog_status != OTLP_OK)
    return watchdog_status;
  uint64_t interval = GOTEL_MS_TO_NS(h->options.metrics_interval_ms ? h->options.metrics_interval_ms : 10000);
  if (now - h->last_metrics_ns >= interval) {
    export_metrics(h);
    h->last_metrics_ns = now;
  }
  gotel_tls_store *previous = gotel_tls_select(h->tls);
  otlp_status_t result = otlp_exporter_tick(h->exporter, 0);
  gotel_tls_select(previous);
  return result;
}
otlp_status_t gotel_drain(gotel_host_t *h) {
  if (!h)
    return OTLP_ERR_NULL;
  export_metrics(h);
  gotel_tls_store *previous = gotel_tls_select(h->tls);
  otlp_status_t result = otlp_exporter_flush(h->exporter);
  gotel_tls_select(previous);
  return result;
}
otlp_status_t gotel_shutdown(gotel_host_t *h) {
  if (!h || !h->exporter)
    return OTLP_ERR_NULL;
  return otlp_exporter_shutdown(h->exporter);
}
otlp_status_t gotel_stats(gotel_host_t *h, otlp_exporter_stats_t *out) {
  return h ? otlp_exporter_get_stats(h->exporter, out) : OTLP_ERR_NULL;
}

void gotel_set_logger(gotel_host_t *h, otlp_log_fn logger, void *context) {
  if (h)
    otlp_exporter_set_logger(h->exporter, logger, context);
}

const char *gotel_span_name(gotel_host_t *host, const char *name) {
  size_t n = strlen(host->application_name);
  if (host->options.disable_span_name_prefix && n && !strncmp(name, host->application_name, n) && name[n] == '.' &&
      name[n + 1])
    return name + n + 1;
  return name;
}
