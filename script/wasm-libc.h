// Fills gaps in the libc headers that tree-sitter ships for wasm32-unknown-unknown.
// `script/wasm-clang` includes this ahead of every grammar source.
#pragma once

#include <stddef.h>

#ifndef __cplusplus

// tree-sitter-cpp uses `static_assert` through `assert.h`.
#ifndef static_assert
#define static_assert _Static_assert
#endif

// tree-sitter-md uses `isdigit`.
static inline int isdigit(int character) {
  return character >= '0' && character <= '9';
}

#endif
