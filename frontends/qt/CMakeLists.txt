cmake_minimum_required(VERSION 3.16)
project(xuche_qt6_immodule LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 REQUIRED COMPONENTS Core Gui GuiPrivate)

get_filename_component(REPO_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set(FFI_INCLUDE_DIR "${REPO_ROOT}/crates/client-sdk-ffi/include")

if(NOT DEFINED XUCHE_LIB_DIR)
    if(EXISTS "${REPO_ROOT}/target/release/libxuche_client.so")
        set(XUCHE_LIB_DIR "${REPO_ROOT}/target/release")
    else()
        set(XUCHE_LIB_DIR "${REPO_ROOT}/target/debug")
    endif()
endif()
get_filename_component(XUCHE_LIB_ABS "${XUCHE_LIB_DIR}" ABSOLUTE)

if(NOT EXISTS "${XUCHE_LIB_ABS}/libxuche_client.so")
    message(FATAL_ERROR
        "libxuche_client.so not found in ${XUCHE_LIB_ABS}. "
        "Run: cargo build --release -p client-sdk-ffi (or cargo build -p client-sdk-ffi)")
endif()

add_library(xucheplatforminputcontextplugin MODULE
    plugin.hpp
    plugin.cpp
    input_context.hpp
    input_context.cpp
)

set_target_properties(xucheplatforminputcontextplugin PROPERTIES
    PREFIX "lib"
    OUTPUT_NAME "xucheplatforminputcontextplugin"
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/platforminputcontexts"
)
if(NOT CMAKE_SKIP_BUILD_RPATH)
    set_target_properties(xucheplatforminputcontextplugin PROPERTIES
        BUILD_RPATH "${XUCHE_LIB_ABS}"
    )
endif()

target_include_directories(xucheplatforminputcontextplugin PRIVATE
    "${FFI_INCLUDE_DIR}"
)

target_compile_options(xucheplatforminputcontextplugin PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_link_directories(xucheplatforminputcontextplugin PRIVATE
    "${XUCHE_LIB_ABS}"
)

target_link_libraries(xucheplatforminputcontextplugin PRIVATE
    Qt6::Core
    Qt6::Gui
    Qt6::GuiPrivate
    xuche_client
)
