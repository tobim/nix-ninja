cmake_minimum_required(VERSION 3.20)

project(example-cmake VERSION 0.1.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# Compiles a test program while configuring, which needs a working build tool.
include(CheckCXXSourceCompiles)
check_cxx_source_compiles("
  #include <string_view>
  int main() { return std::string_view{\"ok\"}.size() == 2 ? 0 : 1; }
" HAVE_STRING_VIEW)

# Generated while configuring, so build.ninja doesn't list it as an input.
configure_file(config.h.in config.h)

# Generated while building. CMake prefixes the command with `cd <build dir> &&`.
add_custom_command(
  OUTPUT greeting.h
  COMMAND ${CMAKE_COMMAND} -DOUTPUT=greeting.h -P ${CMAKE_CURRENT_SOURCE_DIR}/generate.cmake
  DEPENDS generate.cmake
  COMMENT "Generating greeting.h"
)

# The compile step reaches greeting.h only through the order-only phony target
# `cmake_object_order_depends_target_hello`.
add_executable(hello main.cpp ${CMAKE_CURRENT_BINARY_DIR}/greeting.h)
target_include_directories(hello PRIVATE ${CMAKE_CURRENT_BINARY_DIR})

# Links a build output into the source tree, like a compilation database
# export. The target's own output, CMakeFiles/link-greeting, never exists.
add_custom_target(link-greeting ALL
  COMMAND ${CMAKE_COMMAND} -E create_symlink
          ${CMAKE_CURRENT_BINARY_DIR}/greeting.h ${CMAKE_SOURCE_DIR}/greeting.h
  BYPRODUCTS ${CMAKE_SOURCE_DIR}/greeting.h
  DEPENDS greeting.h)
