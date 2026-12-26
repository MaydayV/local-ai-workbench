#define __STDC_WANT_LIB_EXT1__ 1
#include <arpa/inet.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <limits.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/time.h>
#include <unistd.h>

#ifdef __APPLE__
#include <CoreFoundation/CoreFoundation.h>
#include <CoreServices/CoreServices.h>
#include <Security/Security.h>
#include <dispatch/dispatch.h>
#endif

static void wb_zeroize(void *ptr, size_t len) {
  if (!ptr || len == 0) return;
#ifdef __APPLE__
  memset_s(ptr, len, 0, len);
#else
  volatile unsigned char *p = (volatile unsigned char *)ptr;
  while (len--) *p++ = 0;
#endif
}

/* Returns >= 0 fd on success; -1001 if EWOULDBLOCK; -errno otherwise. */
int wb_open_lock_nofollow(const char *path, int nonblocking) {
  if (!path || !*path) return -EINVAL;
  int fd = open(path, O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0600);
  if (fd < 0) return -errno;
  if (fchmod(fd, 0600) != 0) {
    int e = errno;
    close(fd);
    return -e;
  }
  int flags = LOCK_EX | (nonblocking ? LOCK_NB : 0);
  for (;;) {
    if (flock(fd, flags) == 0) return fd;
    int e = errno;
    if (e == EINTR) continue;
    close(fd);
    if (e == EWOULDBLOCK || e == EAGAIN) return -1001;
    return -e;
  }
}

void wb_unlock_close(int fd) {
  if (fd < 0) return;
  (void)flock(fd, LOCK_UN);
  (void)close(fd);
}

int wb_chmod_path(const char *path, int mode) {
  if (!path || !*path) return -EINVAL;
  if (chmod(path, (mode_t)mode) != 0) return -errno;
  return 0;
}

int wb_file_mode_bits(const char *path) {
  struct stat st;
  if (!path || lstat(path, &st) != 0) return -errno;
  return (int)(st.st_mode & 0777);
}

/*
 * Atomic private write:
 * - Exclusive O_CREAT|O_EXCL|O_WRONLY|O_NOFOLLOW temp file with `mode` (e.g. 0600)
 * - fchmod(mode), full write loop, fsync(tmp), close(tmp)
 * - rename(tmp, path)
 * - fsync(parent dir): returns 1 if rename succeeded but dir fsync failed (post-replace uncertain),
 *   0 on complete success, < 0 on pre-rename failure.
 */
static uint64_t wb_tmp_seq = 0;

int wb_atomic_write_private(const char *path, const uint8_t *data, int64_t len, int mode) {
  if (!path || !*path || len < 0) return -EINVAL;
  size_t plen = strlen(path);
  char *parent = (char *)malloc(plen + 2);
  if (!parent) return -ENOMEM;
  memcpy(parent, path, plen + 1);
  char *slash = strrchr(parent, '/');
  if (!slash) {
    parent[0] = '.';
    parent[1] = '\0';
  } else if (slash == parent) {
    parent[1] = '\0';
  } else {
    *slash = '\0';
  }

  struct timeval tv;
  gettimeofday(&tv, NULL);
  uint64_t seq = __sync_fetch_and_add(&wb_tmp_seq, 1);
  size_t tcap = plen + 96;
  char *tmp = (char *)malloc(tcap);
  if (!tmp) {
    free(parent);
    return -ENOMEM;
  }
  snprintf(tmp, tcap, "%s.tmp.%d.%lld.%lld.%llu", path, (int)getpid(),
           (long long)tv.tv_sec, (long long)tv.tv_usec, (unsigned long long)seq);

  int fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, (mode_t)mode);
  if (fd < 0) {
    int e = errno;
    free(tmp);
    free(parent);
    return -e;
  }
  if (fchmod(fd, (mode_t)mode) != 0) {
    int e = errno;
    close(fd);
    unlink(tmp);
    free(tmp);
    free(parent);
    return -e;
  }

  int64_t off = 0;
  while (off < len) {
    ssize_t n = write(fd, data + off, (size_t)(len - off));
    if (n < 0) {
      if (errno == EINTR) continue;
      int e = errno;
      close(fd);
      unlink(tmp);
      free(tmp);
      free(parent);
      return -e;
    }
    off += (int64_t)n;
  }

  if (fsync(fd) != 0) {
    int e = errno;
    close(fd);
    unlink(tmp);
    free(tmp);
    free(parent);
    return -e;
  }
  if (close(fd) != 0) {
    int e = errno;
    unlink(tmp);
    free(tmp);
    free(parent);
    return -e;
  }

  if (rename(tmp, path) != 0) {
    int e = errno;
    unlink(tmp);
    free(tmp);
    free(parent);
    return -e;
  }
  free(tmp);

  int dir_rc = 1;
  int dfd = open(parent, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (dfd >= 0) {
    dir_rc = (fsync(dfd) == 0) ? 0 : 1;
    close(dfd);
  }
  free(parent);
  return dir_rc;
}

double wb_disk_free_gb(const char *path) {
  if (!path || !*path) return 0.0;
  struct statvfs st;
  memset(&st, 0, sizeof(st));
  if (statvfs(path, &st) != 0) return 0.0;
  double free_bytes = (double)st.f_bavail * (double)st.f_frsize;
  double gb = free_bytes / (1024.0 * 1024.0 * 1024.0);
  return (double)((int64_t)(gb * 10.0 + 0.5)) / 10.0;
}

int wb_count_open_fds(void) {
  DIR *d = opendir("/dev/fd");
  if (!d) return 0;
  int count = 0;
  struct dirent *ent;
  while ((ent = readdir(d)) != NULL) {
    if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) continue;
    count++;
  }
  closedir(d);
  return count > 0 ? count - 1 : 0; /* exclude the DIR fd itself */
}

int64_t wb_rusage_maxrss_bytes(void) {
  struct rusage ru;
  memset(&ru, 0, sizeof(ru));
  if (getrusage(RUSAGE_SELF, &ru) != 0) return 0;
  if (ru.ru_maxrss < 0) return 0;
#ifdef __APPLE__
  return (int64_t)ru.ru_maxrss;
#else
  return (int64_t)ru.ru_maxrss * 1024LL;
#endif
}

/* Returns 1 if host has at least one UP|RUNNING non-loopback non-link-local IPv4/IPv6 interface. */
int wb_has_external_interface(void) {
  struct ifaddrs *head = NULL;
  if (getifaddrs(&head) != 0 || !head) {
    return 1; /* fail open matching Rust net.rs */
  }
  unsigned int req = IFF_UP | IFF_RUNNING;
  int found = 0;
  for (struct ifaddrs *cur = head; cur != NULL; cur = cur->ifa_next) {
    if ((cur->ifa_flags & req) != req) continue;
    if ((cur->ifa_flags & IFF_LOOPBACK) != 0) continue;
    if (!cur->ifa_addr) continue;
    int fam = cur->ifa_addr->sa_family;
    if (fam == AF_INET) {
      struct sockaddr_in sin;
      memcpy(&sin, cur->ifa_addr, sizeof(sin));
      uint32_t addr = ntohl(sin.sin_addr.s_addr);
      uint8_t a = (uint8_t)((addr >> 24) & 0xff);
      uint8_t b = (uint8_t)((addr >> 16) & 0xff);
      if (addr == 0) continue;           /* 0.0.0.0 */
      if (a == 127) continue;            /* loopback */
      if (a == 169 && b == 254) continue;/* link-local */
      found = 1;
      break;
    } else if (fam == AF_INET6) {
      struct sockaddr_in6 sin6;
      memcpy(&sin6, cur->ifa_addr, sizeof(sin6));
      const uint8_t *b = sin6.sin6_addr.s6_addr;
      int all_zero = 1;
      for (int i = 0; i < 16; i++) {
        if (b[i] != 0) { all_zero = 0; break; }
      }
      if (all_zero) continue;
      int is_loop = 1;
      for (int i = 0; i < 15; i++) if (b[i] != 0) { is_loop = 0; break; }
      if (is_loop && b[15] == 1) continue;
      if (b[0] == 0xfe && (b[1] & 0xc0) == 0x80) continue; /* fe80::/10 link-local */
      found = 1;
      break;
    }
  }
  freeifaddrs(head);
  return found;
}

/* Check IPC socket parent dir ownership/mode & unlink stale socket ONLY if S_ISSOCK.
 * Returns 0 on ok, -1 if parent dir unsafe/unowned (must be owner-only 0700), -2 if existing path is not a socket. */
int wb_prepare_ipc_socket_path(const char *sock_path) {
  if (!sock_path || !*sock_path) return -EINVAL;
  size_t plen = strlen(sock_path);
  char *parent = (char *)malloc(plen + 2);
  if (!parent) return -ENOMEM;
  memcpy(parent, sock_path, plen + 1);
  char *slash = strrchr(parent, '/');
  if (!slash) {
    parent[0] = '.';
    parent[1] = '\0';
  } else if (slash == parent) {
    parent[1] = '\0';
  } else {
    *slash = '\0';
  }
  struct stat dst;
  if (stat(parent, &dst) != 0) {
    int e = errno;
    free(parent);
    return -e;
  }
  free(parent);
  if (!S_ISDIR(dst.st_mode)) return -ENOTDIR;
  if (dst.st_uid != geteuid() || (dst.st_mode & 0077) != 0) return -1;

  struct stat sst;
  if (lstat(sock_path, &sst) == 0) {
    if (!S_ISSOCK(sst.st_mode)) return -2;
    if (unlink(sock_path) != 0) return -errno;
  }
  return 0;
}

int wb_getpid(void) {
  return (int)getpid();
}

int wb_getppid(void) {
  return (int)getppid();
}

int wb_set_umask(int mask) {
  return (int)umask((mode_t)mask);
}

/* Read one strict single bounded line from stdin (fd 0).
 * Accepts optional single trailing LF or CRLF (or EOF); rejects embedded NUL,
 * standalone CR not followed by LF/EOF, or extra trailing lines (-EINVAL).
 * Returns length >= 0, -E2BIG if the line exceeds cap bytes (zeroizing out_buf), or -errno. */
int64_t wb_read_stdin_line(uint8_t *out_buf, int64_t cap) {
  if (!out_buf || cap <= 0) return -EINVAL;
  int64_t n = 0;
  int saw_eol_or_eof = 0;
  int saw_cr = 0;
  while (1) {
    uint8_t ch = 0;
    ssize_t r = read(0, &ch, 1);
    if (r == 0) {
      saw_eol_or_eof = 1;
      break;
    }
    if (r < 0) {
      if (errno == EINTR) continue;
      wb_zeroize(out_buf, (size_t)cap);
      return -(int64_t)errno;
    }
    if (ch == 0) {
      wb_zeroize(out_buf, (size_t)cap);
      return -(int64_t)EINVAL;
    }
    if (ch == '\n') {
      saw_eol_or_eof = 1;
      /* On non-TTY pipes, reject immediately-buffered trailing lines without blocking interactive stdin (F10). */
      if (!isatty(0)) {
        struct pollfd pfd;
        pfd.fd = 0;
        pfd.events = POLLIN;
        pfd.revents = 0;
        if (poll(&pfd, 1, 0) > 0 && (pfd.revents & POLLIN)) {
          uint8_t extra = 0;
          ssize_t er = 0;
          do {
            er = read(0, &extra, 1);
          } while (er < 0 && errno == EINTR);
          if (er > 0) {
            wb_zeroize(out_buf, (size_t)cap);
            return -(int64_t)EINVAL;
          }
          if (er < 0) {
            wb_zeroize(out_buf, (size_t)cap);
            return -(int64_t)errno;
          }
        }
      }
      break;
    }
    if (saw_cr) {
      /* Standalone CR followed by a non-LF byte is rejected. */
      wb_zeroize(out_buf, (size_t)cap);
      return -(int64_t)EINVAL;
    }
    if (ch == '\r') {
      saw_cr = 1;
      continue;
    }
    if (n >= cap) {
      wb_zeroize(out_buf, (size_t)cap);
      return -(int64_t)E2BIG;
    }
    out_buf[n++] = ch;
  }
  if (!saw_eol_or_eof) {
    wb_zeroize(out_buf, (size_t)cap);
    return -(int64_t)E2BIG;
  }
  return n;
}

/* Returns peer euid >= 0 on success, -errno on error. */
int64_t wb_getpeereid(int fd) {
#ifdef __APPLE__
  uid_t euid = 0;
  gid_t egid = 0;
  if (getpeereid(fd, &euid, &egid) != 0) return -(int64_t)errno;
  return (int64_t)euid;
#else
  (void)fd;
  return -(int64_t)ENOSYS;
#endif
}

/*
 * macOS Keychain (Security.framework) bridge matching core/src/keychain.rs (R4):
 * - If access_group is non-empty: query Data Protection Keychain first; fallback on
 *   errSecMissingEntitlement (-34018) or errSecItemNotFound (-25300) to legacy keychain.
 * - Returns OSStatus (0 == errSecSuccess); out_len set on success; internal buffers zeroized.
 */
#ifdef __APPLE__
static CFStringRef wb_cfstr(const char *s) {
  return CFStringCreateWithCString(kCFAllocatorDefault, s, kCFStringEncodingUTF8);
}

static int32_t wb_kc_get_one(const char *service, const char *account, const char *group,
                             uint8_t *out_buf, int64_t out_cap, int64_t *out_len) {
  CFStringRef cf_svc = wb_cfstr(service);
  CFStringRef cf_acc = wb_cfstr(account);
  if (!cf_svc || !cf_acc) {
    if (cf_svc) CFRelease(cf_svc);
    if (cf_acc) CFRelease(cf_acc);
    return (int32_t)errSecAllocate;
  }
  CFMutableDictionaryRef q = CFDictionaryCreateMutable(
      kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
  CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
  CFDictionarySetValue(q, kSecAttrService, cf_svc);
  CFDictionarySetValue(q, kSecAttrAccount, cf_acc);
  CFDictionarySetValue(q, kSecReturnData, kCFBooleanTrue);
  CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitOne);
  CFStringRef cf_grp = NULL;
  if (group && *group) {
    cf_grp = wb_cfstr(group);
    if (cf_grp) {
      CFDictionarySetValue(q, kSecAttrAccessGroup, cf_grp);
      CFDictionarySetValue(q, kSecUseDataProtectionKeychain, kCFBooleanTrue);
    }
  }

  CFTypeRef res = NULL;
  OSStatus st = SecItemCopyMatching(q, &res);
  CFRelease(q);
  CFRelease(cf_svc);
  CFRelease(cf_acc);
  if (cf_grp) CFRelease(cf_grp);

  if (st == errSecSuccess && res && CFGetTypeID(res) == CFDataGetTypeID()) {
    CFDataRef data = (CFDataRef)res;
    CFIndex len = CFDataGetLength(data);
    if (len > out_cap) {
      CFRelease(res);
      return -50; /* errSecParam / buffer too small */
    }
    if (len > 0) {
      memcpy(out_buf, CFDataGetBytePtr(data), (size_t)len);
    }
    *out_len = (int64_t)len;
    CFRelease(res);
    return 0;
  }
  if (res) CFRelease(res);
  return (int32_t)st;
}

int32_t wb_keychain_get(const char *service, const char *account, const char *group,
                        uint8_t *out_buf, int64_t out_cap, int64_t *out_len) {
  if (!service || !account || !out_buf || !out_len || out_cap <= 0) return -50;
  *out_len = 0;
  if (group && *group) {
    int32_t st = wb_kc_get_one(service, account, group, out_buf, out_cap, out_len);
    if (st == 0) return 0;
    if (st != -34018 && st != -25300) return st;
  }
  return wb_kc_get_one(service, account, NULL, out_buf, out_cap, out_len);
}

static int32_t wb_kc_set_one(const char *service, const char *account, const char *group,
                             const uint8_t *val, int64_t val_len) {
  CFStringRef cf_svc = wb_cfstr(service);
  CFStringRef cf_acc = wb_cfstr(account);
  CFDataRef cf_val = CFDataCreate(kCFAllocatorDefault, val, (CFIndex)val_len);
  if (!cf_svc || !cf_acc || !cf_val) {
    if (cf_svc) CFRelease(cf_svc);
    if (cf_acc) CFRelease(cf_acc);
    if (cf_val) CFRelease(cf_val);
    return (int32_t)errSecAllocate;
  }
  CFMutableDictionaryRef q = CFDictionaryCreateMutable(
      kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
  CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
  CFDictionarySetValue(q, kSecAttrService, cf_svc);
  CFDictionarySetValue(q, kSecAttrAccount, cf_acc);
  CFStringRef cf_grp = NULL;
  if (group && *group) {
    cf_grp = wb_cfstr(group);
    if (cf_grp) {
      CFDictionarySetValue(q, kSecAttrAccessGroup, cf_grp);
      CFDictionarySetValue(q, kSecUseDataProtectionKeychain, kCFBooleanTrue);
    }
  }
  CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
      kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
  CFDictionarySetValue(attrs, kSecValueData, cf_val);

  OSStatus st = SecItemUpdate(q, attrs);
  if (st == errSecItemNotFound) {
    CFDictionarySetValue(q, kSecValueData, cf_val);
    st = SecItemAdd(q, NULL);
  }
  CFRelease(attrs);
  CFRelease(q);
  CFRelease(cf_svc);
  CFRelease(cf_acc);
  CFRelease(cf_val);
  if (cf_grp) CFRelease(cf_grp);
  return (int32_t)st;
}

static int32_t wb_kc_del_one(const char *service, const char *account, const char *group);

int32_t wb_keychain_set(const char *service, const char *account, const char *group,
                        const uint8_t *val, int64_t val_len) {
  if (!service || !account || !val || val_len <= 0) return -50;
  if (group && *group) {
    int32_t st = wb_kc_set_one(service, account, group, val, val_len);
    if (st == 0) {
      /* F6: Only prune stale default-keychain duplicate for the active LLM slot (leave Feishu accounts untouched). */
      if (strcmp(account, "llm_api_key") == 0) {
        int32_t del_st = wb_kc_del_one(service, account, NULL);
        if (del_st != 0 && del_st != -25300) return del_st;
      }
      return 0;
    }
    if (st != -34018) return st;
  }
  return wb_kc_set_one(service, account, NULL, val, val_len);
}

static int32_t wb_kc_del_one(const char *service, const char *account, const char *group) {
  CFStringRef cf_svc = wb_cfstr(service);
  CFStringRef cf_acc = wb_cfstr(account);
  if (!cf_svc || !cf_acc) {
    if (cf_svc) CFRelease(cf_svc);
    if (cf_acc) CFRelease(cf_acc);
    return (int32_t)errSecAllocate;
  }
  CFMutableDictionaryRef q = CFDictionaryCreateMutable(
      kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
  CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
  CFDictionarySetValue(q, kSecAttrService, cf_svc);
  CFDictionarySetValue(q, kSecAttrAccount, cf_acc);
  CFStringRef cf_grp = NULL;
  if (group && *group) {
    cf_grp = wb_cfstr(group);
    if (cf_grp) {
      CFDictionarySetValue(q, kSecAttrAccessGroup, cf_grp);
      CFDictionarySetValue(q, kSecUseDataProtectionKeychain, kCFBooleanTrue);
    }
  }
  OSStatus st = SecItemDelete(q);
  CFRelease(q);
  CFRelease(cf_svc);
  CFRelease(cf_acc);
  if (cf_grp) CFRelease(cf_grp);
  return (int32_t)st;
}

int32_t wb_keychain_delete(const char *service, const char *account, const char *group) {
  if (!service || !account) return -50;
  int32_t st_dp = 0;
  if (group && *group) {
    st_dp = wb_kc_del_one(service, account, group);
    if (st_dp != 0 && st_dp != -25300 && st_dp != -34018) return st_dp;
  }
  int32_t st_leg = wb_kc_del_one(service, account, NULL);
  if (st_leg == 0 || st_leg == -25300) return 0;
  return st_leg;
}

void wb_zeroize_ptr(void *ptr, int64_t len) {
  if (ptr && len > 0) wb_zeroize(ptr, (size_t)len);
}
#else
int32_t wb_keychain_get(const char *s, const char *a, const char *g, uint8_t *b, int64_t c, int64_t *l) {
  (void)s; (void)a; (void)g; (void)b; (void)c; (void)l; return -1;
}
int32_t wb_keychain_set(const char *s, const char *a, const char *g, const uint8_t *v, int64_t l) {
  (void)s; (void)a; (void)g; (void)v; (void)l; return -1;
}
int32_t wb_keychain_delete(const char *s, const char *a, const char *g) {
  (void)s; (void)a; (void)g; return -1;
}
void wb_zeroize_ptr(void *ptr, int64_t len) {
  if (ptr && len > 0) wb_zeroize(ptr, (size_t)len);
}
#endif

/*
 * Bounded O_NOFOLLOW|O_NONBLOCK regular-file read (for WAV/untrusted media).
 * Returns 0 on success (*out_buf malloc'd, caller frees via wb_free_buf),
 * -1002 if not regular file, -1003 if > max_bytes, -errno otherwise.
 */
int wb_read_regular_file_nofollow(const char *path, int64_t max_bytes,
                                  uint8_t **out_buf, int64_t *out_len) {
  if (!path || !*path || max_bytes <= 0 || !out_buf || !out_len) return -EINVAL;
  *out_buf = NULL;
  *out_len = 0;
  int fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
  if (fd < 0) return -errno;
  struct stat st;
  if (fstat(fd, &st) != 0) {
    int e = errno;
    close(fd);
    return -e;
  }
  if (!S_ISREG(st.st_mode)) {
    close(fd);
    return -1002;
  }
  if (st.st_size > max_bytes) {
    close(fd);
    return -1003;
  }
  size_t cap = (st.st_size > 0 && st.st_size < max_bytes) ? (size_t)st.st_size + 1 : 4096;
  if (cap > (size_t)max_bytes + 1) cap = (size_t)max_bytes + 1;
  uint8_t *buf = (uint8_t *)malloc(cap);
  if (!buf) {
    close(fd);
    return -ENOMEM;
  }
  int64_t total = 0;
  for (;;) {
    if (total > max_bytes) {
      free(buf);
      close(fd);
      return -1003;
    }
    if ((size_t)total == cap) {
      size_t ncap = cap * 2;
      if (ncap > (size_t)max_bytes + 1) ncap = (size_t)max_bytes + 1;
      uint8_t *nb = (uint8_t *)realloc(buf, ncap);
      if (!nb) {
        free(buf);
        close(fd);
        return -ENOMEM;
      }
      buf = nb;
      cap = ncap;
    }
    size_t want = cap - (size_t)total;
    ssize_t n = read(fd, buf + total, want);
    if (n < 0) {
      if (errno == EINTR) continue;
      int e = errno;
      free(buf);
      close(fd);
      return -e;
    }
    if (n == 0) break;
    total += (int64_t)n;
  }
  close(fd);
  if (total > max_bytes) {
    free(buf);
    return -1003;
  }
  *out_buf = buf;
  *out_len = total;
  return 0;
}

void wb_free_buf(void *ptr) {
  free(ptr);
}

/* --- Hardened Sherpa-ONNX Speaker Embedding Extraction (R24) --- */
typedef struct {
  const char *model;
  int32_t num_threads;
  int32_t debug;
  const char *provider;
} WbSherpaExtractorConfig;

typedef const void *(*WbFnCreateExtractor)(const WbSherpaExtractorConfig *);
typedef void (*WbFnDestroyExtractor)(const void *);
typedef int32_t (*WbFnExtractorDim)(const void *);
typedef const void *(*WbFnCreateStream)(const void *);
typedef void (*WbFnDestroyStream)(const void *);
typedef void (*WbFnAcceptWaveform)(const void *, int32_t, const float *, int32_t);
typedef void (*WbFnInputFinished)(const void *);
typedef int32_t (*WbFnIsReady)(const void *, const void *);
typedef const float *(*WbFnComputeEmbedding)(const void *, const void *);
typedef void (*WbFnDestroyEmbedding)(const float *);

static int wb_path_has_prefix_boundary(const char *path, const char *prefix) {
  if (!path || !prefix || !*prefix) return 0;
  size_t plen = strlen(prefix);
  while (plen > 1 && prefix[plen - 1] == '/') plen--;
  if (strncmp(path, prefix, plen) != 0) return 0;
  return path[plen] == '\0' || path[plen] == '/';
}

static void wb_set_err(char *err_buf, int32_t err_cap, const char *msg) {
  if (!err_buf || err_cap <= 0) return;
  if (!msg) msg = "unknown error";
  snprintf(err_buf, (size_t)err_cap, "%s", msg);
}

/*
 * Verifies dylib provenance (non-symlink, canonical inside trusted_root or system prefix,
 * regular file, non-group/world-writable, owned by current euid or root in system prefix,
 * and parent dir non-group/world-writable & owned by current euid or root in system prefix).
 * Returns 0 on ok (writing canonical path to canon_out), < 0 on rejection (message in err_buf).
 */
int wb_verify_sherpa_dylib_provenance(const char *dylib_path, const char *sherpa_bin_dir,
                                      const char *trusted_root, char *canon_out, int32_t canon_cap,
                                      char *err_buf, int32_t err_cap) {
  if (!dylib_path || !*dylib_path || !canon_out || canon_cap <= 0) {
    wb_set_err(err_buf, err_cap, "invalid sherpa dylib path");
    return -10;
  }
  struct stat lst;
  if (lstat(dylib_path, &lst) != 0) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib lstat failed");
    return -11;
  }
  if (S_ISLNK(lst.st_mode) || !S_ISREG(lst.st_mode)) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib must be a regular non-symlink file");
    return -10;
  }
  char canon[PATH_MAX];
  if (!realpath(dylib_path, canon)) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib canonicalize failed");
    return -11;
  }
  int in_sys = wb_path_has_prefix_boundary(canon, "/opt/homebrew") ||
               wb_path_has_prefix_boundary(canon, "/usr/local");
  int in_trusted = 0;
  char root_canon[PATH_MAX];
  if (trusted_root && *trusted_root) {
    if (realpath(trusted_root, root_canon)) {
      in_trusted = wb_path_has_prefix_boundary(canon, root_canon);
    }
  } else if (sherpa_bin_dir && *sherpa_bin_dir) {
    size_t blen = strlen(sherpa_bin_dir);
    char *bcopy = (char *)malloc(blen + 2);
    if (bcopy) {
      memcpy(bcopy, sherpa_bin_dir, blen + 1);
      while (blen > 1 && bcopy[blen - 1] == '/') { bcopy[--blen] = '\0'; }
      char *slash = strrchr(bcopy, '/');
      if (slash && slash != bcopy) {
        *slash = '\0';
        if (realpath(bcopy, root_canon)) {
          in_trusted = wb_path_has_prefix_boundary(canon, root_canon);
        }
      }
      free(bcopy);
    }
  }
  if (!in_trusted && !in_sys) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib resides outside trusted root");
    return -10;
  }
  struct stat st;
  if (stat(canon, &st) != 0 || !S_ISREG(st.st_mode)) {
    wb_set_err(err_buf, err_cap, "canonical sherpa-onnx dylib is not a regular file");
    return -10;
  }
  if ((st.st_mode & 0022) != 0) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib must not be group- or world-writable");
    return -10;
  }
  uid_t euid = geteuid();
  if (st.st_uid != euid && !(in_sys && st.st_uid == 0)) {
    wb_set_err(err_buf, err_cap, "sherpa-onnx dylib owner is not current user or root system prefix");
    return -10;
  }
  char parent[PATH_MAX];
  snprintf(parent, sizeof(parent), "%s", canon);
  char *pslash = strrchr(parent, '/');
  if (pslash) {
    if (pslash == parent) {
      parent[1] = '\0';
    } else {
      *pslash = '\0';
    }
    struct stat pst;
    if (stat(parent, &pst) != 0) {
      wb_set_err(err_buf, err_cap, "sherpa-onnx dylib parent stat failed");
      return -11;
    }
    if ((pst.st_mode & 0022) != 0) {
      wb_set_err(err_buf, err_cap, "sherpa-onnx dylib parent directory must not be group- or world-writable");
      return -10;
    }
    if (pst.st_uid != euid && !(in_sys && pst.st_uid == 0)) {
      wb_set_err(err_buf, err_cap, "sherpa-onnx dylib parent directory owner is not current user or root system prefix");
      return -10;
    }
  }
  if ((int32_t)strlen(canon) >= canon_cap) {
    wb_set_err(err_buf, err_cap, "canonical sherpa dylib path too long");
    return -10;
  }
  snprintf(canon_out, (size_t)canon_cap, "%s", canon);
  return 0;
}

/*
 * Returns:
 *   0  -> embedding extracted (*out_dim > 0)
 *   1  -> graceful None (dlopen failed / extractor returned null / not ready)
 *  -10 -> provenance / invalid input error (err_buf set)
 *  -20 -> missing symbol / proc error (err_buf set)
 */
int wb_sherpa_extract_embedding(const char *dylib_path, const char *sherpa_bin_dir,
                                const char *trusted_root, const char *model_path,
                                const float *samples, int32_t sample_count, int32_t num_threads,
                                float *out_emb, int32_t out_cap, int32_t *out_dim,
                                char *err_buf, int32_t err_cap) {
  if (!out_dim || !out_emb || out_cap <= 0 || !model_path || !samples || sample_count <= 0) {
    wb_set_err(err_buf, err_cap, "invalid sherpa extract arguments");
    return -10;
  }
  *out_dim = 0;
  char canon[PATH_MAX];
  int prc = wb_verify_sherpa_dylib_provenance(dylib_path, sherpa_bin_dir, trusted_root,
                                              canon, (int32_t)sizeof(canon), err_buf, err_cap);
  if (prc != 0) return prc;

  int dl_flags = RTLD_LAZY;
#ifdef RTLD_LOCAL
  dl_flags |= RTLD_LOCAL;
#endif
  void *handle = dlopen(canon, dl_flags);
  if (!handle) {
    const char *de = dlerror();
    wb_set_err(err_buf, err_cap, de ? de : "dlopen failed");
    return 1;
  }

  WbFnCreateExtractor fn_create = (WbFnCreateExtractor)dlsym(handle, "SherpaOnnxCreateSpeakerEmbeddingExtractor");
  WbFnDestroyExtractor fn_destroy = (WbFnDestroyExtractor)dlsym(handle, "SherpaOnnxDestroySpeakerEmbeddingExtractor");
  WbFnExtractorDim fn_dim = (WbFnExtractorDim)dlsym(handle, "SherpaOnnxSpeakerEmbeddingExtractorDim");
  WbFnCreateStream fn_create_stream = (WbFnCreateStream)dlsym(handle, "SherpaOnnxSpeakerEmbeddingExtractorCreateStream");
  WbFnDestroyStream fn_destroy_stream = (WbFnDestroyStream)dlsym(handle, "SherpaOnnxDestroyOnlineStream");
  WbFnAcceptWaveform fn_accept = (WbFnAcceptWaveform)dlsym(handle, "SherpaOnnxOnlineStreamAcceptWaveform");
  WbFnInputFinished fn_finish = (WbFnInputFinished)dlsym(handle, "SherpaOnnxOnlineStreamInputFinished");
  WbFnIsReady fn_is_ready = (WbFnIsReady)dlsym(handle, "SherpaOnnxSpeakerEmbeddingExtractorIsReady");
  WbFnComputeEmbedding fn_compute = (WbFnComputeEmbedding)dlsym(handle, "SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding");
  WbFnDestroyEmbedding fn_destroy_emb = (WbFnDestroyEmbedding)dlsym(handle, "SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding");

  if (!fn_create || !fn_destroy || !fn_dim || !fn_create_stream || !fn_destroy_stream ||
      !fn_accept || !fn_finish || !fn_is_ready || !fn_compute || !fn_destroy_emb) {
    const char *de = dlerror();
    wb_set_err(err_buf, err_cap, de ? de : "missing sherpa-onnx c-api symbol");
    dlclose(handle);
    return -20;
  }

  WbSherpaExtractorConfig cfg;
  cfg.model = model_path;
  cfg.num_threads = num_threads > 0 ? num_threads : 1;
  cfg.debug = 0;
  cfg.provider = "cpu";

  const void *ex = fn_create(&cfg);
  if (!ex) {
    dlclose(handle);
    return 1;
  }
  int32_t dim = fn_dim(ex);
  if (dim <= 0 || dim > out_cap) {
    fn_destroy(ex);
    dlclose(handle);
    return 1;
  }
  const void *stream = fn_create_stream(ex);
  if (!stream) {
    fn_destroy(ex);
    dlclose(handle);
    return 1;
  }
  fn_accept(stream, 16000, samples, sample_count);
  fn_finish(stream);
  if (fn_is_ready(ex, stream) == 0) {
    fn_destroy_stream(stream);
    fn_destroy(ex);
    dlclose(handle);
    return 1;
  }
  const float *emb = fn_compute(ex, stream);
  if (!emb) {
    fn_destroy_stream(stream);
    fn_destroy(ex);
    dlclose(handle);
    return 1;
  }
  memcpy(out_emb, emb, (size_t)dim * sizeof(float));
  *out_dim = dim;
  fn_destroy_emb(emb);
  fn_destroy_stream(stream);
  fn_destroy(ex);
  dlclose(handle);
  return 0;
}

/* --- macOS FSEvents Recursive Watcher Bridge (R26) --- */
#ifdef __APPLE__
typedef struct {
  int pipe_r;
  int pipe_w;
  FSEventStreamRef stream;
  dispatch_queue_t queue;
  char root_dir[PATH_MAX];
  int overflow_flag;
  char rem_buf[8192];
  int rem_len;
} WbFSEventsHandle;

static void wb_fsevents_noop(void *ctx) {
  (void)ctx;
}

static void wb_fsevents_cb(
    ConstFSEventStreamRef streamRef,
    void *clientCallBackInfo,
    size_t numEvents,
    void *eventPaths,
    const FSEventStreamEventFlags eventFlags[],
    const FSEventStreamEventId eventIds[]) {
  (void)streamRef;
  (void)eventFlags;
  (void)eventIds;
  WbFSEventsHandle *h = (WbFSEventsHandle *)clientCallBackInfo;
  if (!h || h->pipe_w < 0 || !eventPaths) return;
  char **paths = (char **)eventPaths;
  for (size_t i = 0; i < numEvents; i++) {
    const char *p = paths[i];
    if (!p || !*p) continue;
    size_t plen = strlen(p);
    if (plen == 0 || plen > PATH_MAX || memchr(p, '\n', plen) != NULL) continue;
    char line[PATH_MAX + 2];
    memcpy(line, p, plen);
    line[plen] = '\n';
    ssize_t wr = write(h->pipe_w, line, plen + 1);
    if (wr != (ssize_t)(plen + 1)) {
      __atomic_store_n(&h->overflow_flag, 1, __ATOMIC_RELEASE);
    }
  }
}

void *wb_fsevents_start(const char *root_dir, double latency_sec) {
  if (!root_dir || !*root_dir) return NULL;
  int fds[2] = {-1, -1};
  if (pipe(fds) != 0) return NULL;
  (void)fcntl(fds[0], F_SETFD, FD_CLOEXEC);
  (void)fcntl(fds[1], F_SETFD, FD_CLOEXEC);
  (void)fcntl(fds[0], F_SETFL, O_NONBLOCK);
  (void)fcntl(fds[1], F_SETFL, O_NONBLOCK);

  WbFSEventsHandle *h = (WbFSEventsHandle *)calloc(1, sizeof(WbFSEventsHandle));
  if (!h) {
    close(fds[0]);
    close(fds[1]);
    return NULL;
  }
  h->pipe_r = fds[0];
  h->pipe_w = fds[1];
  snprintf(h->root_dir, sizeof(h->root_dir), "%s", root_dir);
  h->overflow_flag = 0;

  CFStringRef cf_root = CFStringCreateWithCString(kCFAllocatorDefault, root_dir, kCFStringEncodingUTF8);
  if (!cf_root) {
    close(fds[0]);
    close(fds[1]);
    free(h);
    return NULL;
  }
  CFArrayRef cf_paths = CFArrayCreate(kCFAllocatorDefault, (const void **)&cf_root, 1, &kCFTypeArrayCallBacks);
  CFRelease(cf_root);
  if (!cf_paths) {
    close(fds[0]);
    close(fds[1]);
    free(h);
    return NULL;
  }

  FSEventStreamContext ctx;
  memset(&ctx, 0, sizeof(ctx));
  ctx.info = h;
  double lat = latency_sec > 0.01 ? latency_sec : 0.05;
  FSEventStreamCreateFlags flags = kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagNoDefer;
  h->stream = FSEventStreamCreate(
      kCFAllocatorDefault,
      wb_fsevents_cb,
      &ctx,
      cf_paths,
      kFSEventStreamEventIdSinceNow,
      lat,
      flags);
  CFRelease(cf_paths);
  if (!h->stream) {
    close(fds[0]);
    close(fds[1]);
    free(h);
    return NULL;
  }
  h->queue = dispatch_queue_create("com.local-ai-workbench.fsevents", DISPATCH_QUEUE_SERIAL);
  if (!h->queue) {
    FSEventStreamRelease(h->stream);
    close(fds[0]);
    close(fds[1]);
    free(h);
    return NULL;
  }
  FSEventStreamSetDispatchQueue(h->stream, h->queue);
  if (!FSEventStreamStart(h->stream)) {
    FSEventStreamInvalidate(h->stream);
    FSEventStreamRelease(h->stream);
    dispatch_sync_f(h->queue, NULL, wb_fsevents_noop);
    dispatch_release(h->queue);
    close(fds[0]);
    close(fds[1]);
    free(h);
    return NULL;
  }
  return (void *)h;
}

static int wb_fsevents_pop_line(WbFSEventsHandle *h, char *out_buf, int out_cap) {
  for (int i = 0; i < h->rem_len; i++) {
    if (h->rem_buf[i] == '\n') {
      int copy_len = i < out_cap - 1 ? i : out_cap - 1;
      if (copy_len > 0) memcpy(out_buf, h->rem_buf, (size_t)copy_len);
      out_buf[copy_len] = '\0';
      int remain = h->rem_len - (i + 1);
      if (remain > 0) memmove(h->rem_buf, h->rem_buf + i + 1, (size_t)remain);
      h->rem_len = remain;
      return copy_len;
    }
  }
  return -1;
}

/* Returns >0 path len, 0 on timeout, <0 on closed/error. */
int wb_fsevents_poll_path(void *ptr, int timeout_ms, char *out_buf, int out_cap) {
  WbFSEventsHandle *h = (WbFSEventsHandle *)ptr;
  if (!h || h->pipe_r < 0 || !out_buf || out_cap <= 1) return -EINVAL;
  out_buf[0] = '\0';
  int existing = wb_fsevents_pop_line(h, out_buf, out_cap);
  if (existing >= 0) return existing;
  if (__atomic_exchange_n(&h->overflow_flag, 0, __ATOMIC_ACQ_REL) != 0) {
    int rlen = (int)strlen(h->root_dir);
    int copy_len = rlen < out_cap - 1 ? rlen : out_cap - 1;
    if (copy_len > 0) memcpy(out_buf, h->root_dir, (size_t)copy_len);
    out_buf[copy_len] = '\0';
    return copy_len;
  }

  struct pollfd pfd;
  pfd.fd = h->pipe_r;
  pfd.events = POLLIN;
  pfd.revents = 0;
  int prc = poll(&pfd, 1, timeout_ms);
  if (prc == 0) return 0;
  if (prc < 0) return errno == EINTR ? 0 : -errno;
  if ((pfd.revents & POLLIN) == 0) {
    return (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) ? -1 : 0;
  }
  int space = (int)sizeof(h->rem_buf) - h->rem_len;
  if (space <= 0) {
    h->rem_len = 0;
    space = (int)sizeof(h->rem_buf);
  }
  ssize_t n = read(h->pipe_r, h->rem_buf + h->rem_len, (size_t)space);
  if (n < 0) {
    if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) return 0;
    return -errno;
  }
  if (n == 0) return -1;
  h->rem_len += (int)n;
  int got = wb_fsevents_pop_line(h, out_buf, out_cap);
  return got >= 0 ? got : 0;
}

void wb_fsevents_stop(void *ptr) {
  WbFSEventsHandle *h = (WbFSEventsHandle *)ptr;
  if (!h) return;
  if (h->stream) {
    FSEventStreamStop(h->stream);
    FSEventStreamInvalidate(h->stream);
    FSEventStreamRelease(h->stream);
    h->stream = NULL;
  }
  if (h->queue) {
    dispatch_sync_f(h->queue, NULL, wb_fsevents_noop);
    dispatch_release(h->queue);
    h->queue = NULL;
  }
  if (h->pipe_w >= 0) { close(h->pipe_w); h->pipe_w = -1; }
  if (h->pipe_r >= 0) { close(h->pipe_r); h->pipe_r = -1; }
  free(h);
}
#else
void *wb_fsevents_start(const char *r, double l) { (void)r; (void)l; return NULL; }
int wb_fsevents_poll_path(void *p, int t, char *b, int c) { (void)p; (void)t; (void)b; (void)c; return -1; }
void wb_fsevents_stop(void *p) { (void)p; }
#endif
