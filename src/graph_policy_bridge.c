// In-process C bridge linking Bend 2.0.41's compiled graph policy into sifttext.
#define main sifttext_bend_unused_main
#include "../build/graph-policy.c"
#undef main

#include <stddef.h>

#define SIFTTEXT_BEND_NAT_MAX ((uint64_t)NAT_IMM)

static pthread_mutex_t sifttext_bend_lock = PTHREAD_MUTEX_INITIALIZER;

// Evaluates ValidationPolicy.eval_wire on an in-memory sequence of Bend Nat words.
// Return codes:
//   2 = valid / preserved
//   1 = reject
//   0 = malformed wire / graph
//  -1 = invalid input (NULL pointer or word > NAT_IMM)
//  -2 = memory reservation failed
__attribute__((visibility("default")))
int32_t sifttext_bend_eval(const uint64_t *words, size_t len) {
  if (len > 0 && words == NULL) {
    return -1;
  }
  for (size_t i = 0; i < len; i += 1) {
    if (words[i] > SIFTTEXT_BEND_NAT_MAX) {
      return -1;
    }
  }

  pthread_mutex_lock(&sifttext_bend_lock);

  // Allocate Bend's virtual evaluation stack with a trailing guard page
  // without installing signal handlers that would overwrite Rust's handlers.
  long page = sysconf(_SC_PAGESIZE);
  size_t guard = (page > 0 && (size_t)page > 16384) ? (size_t)page : 16384;
  size_t stk_len = (size_t)1ull << 31;
  size_t stk_total = stk_len + guard;
  char *stk_mem = mmap(
      NULL,
      stk_total,
      PROT_READ | PROT_WRITE,
      MAP_PRIVATE | MAP_ANON | MAP_NORESERVE,
      -1,
      0);
  if (stk_mem == MAP_FAILED) {
    pthread_mutex_unlock(&sifttext_bend_lock);
    return -2;
  }
  if (mprotect(stk_mem + stk_len, guard, PROT_NONE) != 0) {
    munmap(stk_mem, stk_total);
    pthread_mutex_unlock(&sifttext_bend_lock);
    return -2;
  }

  // Reserve a fresh 8 GiB virtual corpus (zero physical RAM until touched).
  u64 size = (1ull << 33) & ~16383ull;
  void *corpus_mem = NULL;
  for (u64 hint = 1ull << 45; hint > size; hint /= 2) {
    if (corpus_at((void *)hint, size)) {
      corpus_mem = (void *)hint;
      break;
    }
  }
  if (corpus_mem == NULL) {
    corpus_mem = pool_try(NULL, size);
    if (corpus_mem == MAP_FAILED) {
      munmap(stk_mem, stk_total);
      pthread_mutex_unlock(&sifttext_bend_lock);
      return -2;
    }
  }

  memset(ALC, 0, sizeof(ALC));
  bank_lock = 0;
  io_gpu = false;
  KEEP_WORDS = CAP_WORDS;
  pool_size = 1;
  io_stk = (DEV Term *)stk_mem;
  CORPUS = (u64 *)corpus_mem;
  u64 *H = CORPUS;

  corpus_lay(H, size);
  memcpy(H + STAT_OFF, STAT_IMG, STAT_LEN * sizeof(u64));
  a32_store(a32_at(H, H_BUMP), 1);

  Env e = { H, ALC[0] };
  Term xs = term_pak(CID_Nil, 0);
  for (size_t i = len; i > 0; i -= 1) {
    xs = io_node(e, CID_Con, (Term)words[i - 1], xs);
  }

  u64 loc = task_node(e, FID_eval_wire, TERM_HOLE, 0, 0);
  H[loc] = xs;
  Term out = corpus_eval(H, term_tsk(FID_eval_wire, loc));
  int32_t verdict = (int32_t)(u32)out;

  // Release all Bend pages immediately so Bend and tokenizer working sets
  // never overlap and subsequent evaluations begin on a pristine heap.
  u64 mapped_size = corpus_size;
  CORPUS = NULL;
  corpus_size = 0;
  io_stk = NULL;
  memset(ALC, 0, sizeof(ALC));
  munmap(H, mapped_size);
  munmap(stk_mem, stk_total);

  pthread_mutex_unlock(&sifttext_bend_lock);
  return verdict;
}
