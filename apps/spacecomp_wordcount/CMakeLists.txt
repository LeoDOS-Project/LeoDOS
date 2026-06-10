cmake_minimum_required(VERSION 3.19)

include(${CMAKE_CURRENT_LIST_DIR}/../cargo_rust_app.cmake)

cargo_rust_app(sc_wordcount LIB spacecomp_wordcount PACKAGE spacecomp-wordcount)
