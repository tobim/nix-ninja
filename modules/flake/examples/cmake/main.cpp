#include "config.h"
#include "greeting.h"

#include <iostream>

static_assert(HAVE_STRING_VIEW, "configure check failed");

int main() {
  std::cout << GREETING << " (version " << EXAMPLE_VERSION << ")" << std::endl;
  return 0;
}
