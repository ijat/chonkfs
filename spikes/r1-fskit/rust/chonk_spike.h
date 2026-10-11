// C ABI of the R1 spike image reader (rust/src/lib.rs).
#pragma once
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

typedef struct ChonkImage ChonkImage;

ChonkImage *chonk_open(const char *path);
void chonk_close(ChonkImage *img);
size_t chonk_count(const ChonkImage *img);
const uint8_t *chonk_entry_name(const ChonkImage *img, size_t i, size_t *len);
uint64_t chonk_entry_size(const ChonkImage *img, size_t i);
ssize_t chonk_read(const ChonkImage *img, size_t i, uint64_t off, uint8_t *buf, size_t len);
