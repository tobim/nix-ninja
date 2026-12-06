#include "greet.h"

#include <filesystem>
#include <fstream>
#include <iostream>
#include <string>

int main() {
  // The message lives in the installed data directory next to bin/.
  auto prefix = std::filesystem::read_symlink("/proc/self/exe")
                  .parent_path()
                  .parent_path();
  std::ifstream file{prefix / "share/example-cmake-install/message.txt"};
  std::string message;
  if (!std::getline(file, message)) {
    std::cerr << "failed to read the installed message" << std::endl;
    return 1;
  }
  std::cout << greeting() << " " << message << std::endl;
  return 0;
}
