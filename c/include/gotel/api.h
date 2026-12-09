// Shared-library visibility and static-consumer linkage.
#pragma once

#if defined(_WIN32)
#  if defined(GOTEL_BUILDING_DLL)
#    define GOTEL_API __declspec(dllexport)
#  elif defined(GOTEL_STATIC)
#    define GOTEL_API
#  else
#    define GOTEL_API __declspec(dllimport)
#  endif
#elif defined(__GNUC__) || defined(__clang__)
#  define GOTEL_API __attribute__((visibility("default")))
#else
#  define GOTEL_API
#endif

#if defined(_WIN32)
#  if defined(GOTEL_CXX_BUILDING_DLL)
#    define GOTEL_CXX_API __declspec(dllexport)
#  elif defined(GOTEL_CXX_STATIC)
#    define GOTEL_CXX_API
#  else
#    define GOTEL_CXX_API __declspec(dllimport)
#  endif
#elif defined(__GNUC__) || defined(__clang__)
#  define GOTEL_CXX_API __attribute__((visibility("default")))
#else
#  define GOTEL_CXX_API
#endif
