cmake_minimum_required(VERSION 3.20)

project(example-cmake-install VERSION 0.1.0 LANGUAGES CXX)

include(GNUInstallDirs)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# A versioned shared library, so the build also creates the libgreet.so.0
# and libgreet.so symlinks.
# Read while configuring, so the configure step depends on its contents.
file(STRINGS greeting-word.txt GREETING_WORD LIMIT_COUNT 1)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS greeting-word.txt)

add_library(greet SHARED greet.cpp)
target_compile_definitions(greet PRIVATE GREETING_WORD="${GREETING_WORD}")
set_target_properties(greet PROPERTIES VERSION ${PROJECT_VERSION} SOVERSION 0)
target_include_directories(greet PUBLIC
  $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
  $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>)

add_executable(hello main.cpp)
target_link_libraries(hello PRIVATE greet)

install(TARGETS greet hello)
install(FILES include/greet.h DESTINATION ${CMAKE_INSTALL_INCLUDEDIR})
# Installed straight from the source tree.
install(FILES message.txt DESTINATION ${CMAKE_INSTALL_DATADIR}/${PROJECT_NAME})
