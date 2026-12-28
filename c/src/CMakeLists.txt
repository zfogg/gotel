set(_gotel_sources gotel.c env.c http.c sql.c clickhouse.c resource.c command.c util/utf8.c)
if(BUILD_SHARED_LIBS)
  add_library(gotel SHARED ${_gotel_sources})
else()
  add_library(gotel STATIC ${_gotel_sources})
endif()

add_library(gotel::gotel ALIAS gotel)
target_compile_definitions(gotel PRIVATE "$<$<CONFIG:Debug>:DEBUG_MEMORY>")
target_compile_features(gotel PUBLIC c_std_23)
set_target_properties(gotel PROPERTIES
  POSITION_INDEPENDENT_CODE ON
  VERSION ${PROJECT_VERSION}
  SOVERSION 0.8
)

cmake_utils_set_explicit_api(gotel)
get_target_property(_api_type gotel TYPE)
if(_api_type STREQUAL "SHARED_LIBRARY")
  target_compile_definitions(gotel PRIVATE GOTEL_BUILDING_DLL)
  if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    target_link_options(gotel PRIVATE "LINKER:--exclude-libs,ALL")
  endif()
else()
  target_compile_definitions(gotel PUBLIC GOTEL_STATIC)
endif()
target_compile_definitions(gotel PRIVATE GOTEL_VERSION="${PROJECT_VERSION}")
target_link_libraries(gotel PRIVATE ${GOTEL_UTF8PROC_TARGET} ${GOTEL_PCRE2_TARGET})
target_include_directories(gotel PRIVATE
  ${PROJECT_SOURCE_DIR}/src
  ${PROJECT_BINARY_DIR}/otlp-tls
  ${otlp_c_SOURCE_DIR}/src
)
if(WIN32)
  target_link_libraries(gotel PRIVATE shell32 advapi32)
endif()
target_include_directories(gotel PUBLIC ${PROJECT_SOURCE_DIR}/include)
target_link_libraries(gotel PUBLIC otlp-c::otlp_c sequel::sequel)
if(GOTEL_WITH_GRPC)
  target_compile_definitions(gotel PRIVATE GOTEL_WITH_GRPC=1)
endif()

if(GOTEL_WITH_SQLITE)
  if(GOTEL_SQLITE_TARGET)
    if(NOT TARGET "${GOTEL_SQLITE_TARGET}")
      message(FATAL_ERROR "GOTEL_SQLITE_TARGET must name an existing CMake target")
    endif()
    set(_gotel_sqlite_target "${GOTEL_SQLITE_TARGET}")
  else()
    find_package(SQLite3 REQUIRED)
    if(TARGET SQLite3::SQLite3)
      set(_gotel_sqlite_target SQLite3::SQLite3)
    elseif(TARGET SQLite::SQLite3)
      set(_gotel_sqlite_target SQLite::SQLite3)
    else()
      message(FATAL_ERROR "FindSQLite3 did not provide a SQLite3 CMake target")
    endif()
  endif()
  target_sources(gotel PRIVATE sqlite.c named.c)
  target_link_libraries(gotel PUBLIC ${_gotel_sqlite_target})
  target_compile_definitions(gotel PUBLIC GOTEL_WITH_SQLITE=1)
endif()

if(PROJECT_IS_TOP_LEVEL OR GOTEL_INSTALL)
  install(TARGETS gotel
    ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
    LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
    RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
  install(DIRECTORY "${PROJECT_SOURCE_DIR}/include/gotel"
    DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")
endif()

option(GOTEL_BUILD_CXX "Build the C++ facade" ON)
option(GOTEL_CXX_USE_LIBCXX "Prefer libc++ when building gotel_cxx with Clang" ${PROJECT_IS_TOP_LEVEL})
if(GOTEL_BUILD_CXX)
  # CMake does not yet map C++27 for Clang, even when Clang supports it.
  if(GOTEL_CXX_STANDARD STREQUAL "27" AND CMAKE_CXX_COMPILER_ID STREQUAL "Clang" AND
     NOT DEFINED CMAKE_CXX27_STANDARD_COMPILE_OPTION)
    if(CMAKE_CXX_COMPILER_FRONTEND_VARIANT STREQUAL "MSVC")
      set(_gotel_cxx27_flag "/clang:-std=c++2d")
    else()
      set(_gotel_cxx27_flag "-std=c++2d")
    endif()
    include(CheckCXXCompilerFlag)
    check_cxx_compiler_flag("${_gotel_cxx27_flag}" _gotel_has_cxx27)
    if(_gotel_has_cxx27)
      set(CMAKE_CXX27_STANDARD_COMPILE_OPTION "${_gotel_cxx27_flag}")
      set(CMAKE_CXX27_EXTENSION_COMPILE_OPTION "${_gotel_cxx27_flag}")
    endif()
  endif()
  add_library(gotel_cxx cxx.cpp)
  add_library(gotel::cxx ALIAS gotel_cxx)
  target_compile_definitions(gotel_cxx PRIVATE "$<$<CONFIG:Debug>:DEBUG_MEMORY>")

cmake_utils_set_explicit_api(gotel_cxx)
get_target_property(_api_type gotel_cxx TYPE)
if(_api_type STREQUAL "SHARED_LIBRARY")
  target_compile_definitions(gotel_cxx PRIVATE GOTEL_CXX_BUILDING_DLL)
  if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    target_link_options(gotel_cxx PRIVATE "LINKER:--exclude-libs,ALL")
  endif()
else()
  target_compile_definitions(gotel_cxx PUBLIC GOTEL_CXX_STATIC)
endif()

  set_target_properties(gotel_cxx PROPERTIES CXX_STANDARD ${GOTEL_CXX_STANDARD} CXX_STANDARD_REQUIRED YES CXX_EXTENSIONS NO POSITION_INDEPENDENT_CODE ON)
  target_include_directories(gotel_cxx PUBLIC
    $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/cxx/include>
    $<INSTALL_INTERFACE:include>)
  find_package(Threads REQUIRED)
  target_link_libraries(gotel_cxx PUBLIC gotel::gotel PRIVATE Threads::Threads)
  if(_gotel_has_cxx27)
    target_compile_options(gotel_cxx PUBLIC "$<$<COMPILE_LANGUAGE:CXX>:${_gotel_cxx27_flag}>")
  endif()
  if(GOTEL_CXX_USE_LIBCXX AND CMAKE_CXX_COMPILER_ID MATCHES "Clang" AND NOT MSVC)
    find_library(GOTEL_LIBCXX NAMES c++ libc++ libcxx)
    if(GOTEL_LIBCXX)
      target_compile_options(gotel_cxx PUBLIC -stdlib=libc++)
      target_link_options(gotel_cxx INTERFACE -stdlib=libc++)
    endif()
  endif()
  if(PROJECT_IS_TOP_LEVEL OR GOTEL_INSTALL)
    install(TARGETS gotel_cxx
      ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
      LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
      RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
    install(DIRECTORY cxx/include/gotel
      DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")
  endif()
endif()
