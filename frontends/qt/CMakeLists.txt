cmake_minimum_required(VERSION 3.16)
project(my_ime_qt6_immodule LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 REQUIRED COMPONENTS Core Gui GuiPrivate)

get_filename_component(REPO_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set(FFI_INCLUDE_DIR "${REPO_ROOT}/crates/client-sdk-ffi/include")

if(NOT DEFINED MY_IME_LIB_DIR)
    if(EXISTS "${REPO_ROOT}/target/release/libmy_ime_client.so")
        set(MY_IME_LIB_DIR "${REPO_ROOT}/target/release")
    else()
        set(MY_IME_LIB_DIR "${REPO_ROOT}/target/debug")
    endif()
endif()
get_filename_component(MY_IME_LIB_ABS "${MY_IME_LIB_DIR}" ABSOLUTE)

if(NOT EXISTS "${MY_IME_LIB_ABS}/libmy_ime_client.so")
    message(FATAL_ERROR
        "libmy_ime_client.so not found in ${MY_IME_LIB_ABS}. "
        "Run: cargo build --release -p client-sdk-ffi (or cargo build -p client-sdk-ffi)")
endif()

add_library(myimeplatforminputcontextplugin MODULE
    plugin.hpp
    plugin.cpp
    input_context.hpp
    input_context.cpp
)

set_target_properties(myimeplatforminputcontextplugin PROPERTIES
    PREFIX "lib"
    OUTPUT_NAME "myimeplatforminputcontextplugin"
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/platforminputcontexts"
    BUILD_RPATH "${MY_IME_LIB_ABS}"
)

target_include_directories(myimeplatforminputcontextplugin PRIVATE
    "${FFI_INCLUDE_DIR}"
)

target_compile_options(myimeplatforminputcontextplugin PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_link_directories(myimeplatforminputcontextplugin PRIVATE
    "${MY_IME_LIB_ABS}"
)

target_link_libraries(myimeplatforminputcontextplugin PRIVATE
    Qt6::Core
    Qt6::Gui
    Qt6::GuiPrivate
    my_ime_client
)
