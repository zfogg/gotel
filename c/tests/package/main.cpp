#include <gotel/gotel.hpp>

int main() {
  const gotel::error error{OTLP_OK};
  return error.message().empty() ? 1 : 0;
}
