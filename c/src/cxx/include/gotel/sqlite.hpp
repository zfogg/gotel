#pragma once

#include <gotel/gotel.hpp>
#include <gotel/sqlite.h>

#include <cstddef>
#include <memory>
#include <utility>

namespace gotel {

/**
 * RAII SQLite trace attachment bound to the active gotel::session lifetime.
 *
 * Retains the backing gotel_host_t until detach() or destruction so a SQLite
 * connection can never outlive the telemetry host it is attached to.
 */
class sqlite_attachment {
public:
  sqlite_attachment() noexcept = default;
  ~sqlite_attachment() noexcept { detach(); }

  sqlite_attachment(const sqlite_attachment &) = delete;
  sqlite_attachment &operator=(const sqlite_attachment &) = delete;

  sqlite_attachment(sqlite_attachment &&other) noexcept
      : keepalive_(std::move(other.keepalive_)), attachment_(other.attachment_) {
    other.attachment_ = nullptr;
  }

  sqlite_attachment &operator=(sqlite_attachment &&other) noexcept {
    if (this != &other) {
      detach();
      keepalive_ = std::move(other.keepalive_);
      attachment_ = other.attachment_;
      other.attachment_ = nullptr;
    }
    return *this;
  }

  /** Attach to db using the currently active gotel::session (no-op if inactive). */
  bool attach(sqlite3 *db, const char *prefix, const gotel_query_t *queries, std::size_t count,
              const gotel_sqlite_options_t *options = nullptr) noexcept {
    detach();
    if (!db)
      return false;
    gotel_host_t *host = nullptr;
    auto keepalive = retain_session_host(&host);
    if (!host)
      return false;
    gotel_sqlite_t *attached = nullptr;
    const otlp_status_t status =
        options ? gotel_sqlite_attach_with_options(host, db, prefix, queries, count, options, &attached)
                : gotel_sqlite_attach(host, db, prefix, queries, count, &attached);
    if (status != OTLP_OK || !attached)
      return false;
    keepalive_ = std::move(keepalive);
    attachment_ = attached;
    return true;
  }

  /** Detach from SQLite and release the retained host lifetime token. */
  void detach() noexcept {
    if (attachment_) {
      gotel_sqlite_detach(attachment_);
      attachment_ = nullptr;
    }
    keepalive_.reset();
  }

  [[nodiscard]] bool attached() const noexcept { return attachment_ != nullptr; }
  [[nodiscard]] gotel_sqlite_t *native() const noexcept { return attachment_; }

  /** Prepare via gotel_sqlite_prepare_v2 when attached, falling back to sqlite3_prepare_v2. */
  [[nodiscard]] int prepare_v2(sqlite3 *db, const char *sql, int bytes, sqlite3_stmt **statement,
                               const char **tail = nullptr) const noexcept {
    if (attachment_)
      return gotel_sqlite_prepare_v2(attachment_, sql, bytes, statement, tail);
    return sqlite3_prepare_v2(db, sql, bytes, statement, tail);
  }

private:
  std::shared_ptr<void> keepalive_;
  gotel_sqlite_t *attachment_ = nullptr;
};

} // namespace gotel
