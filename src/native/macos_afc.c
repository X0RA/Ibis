/* macOS iPhone/iPad AFC bridge using libimobiledevice over Apple's native /var/run/usbmuxd. */
#include <libimobiledevice/afc.h>
#include <libimobiledevice/libimobiledevice.h>
#include <libimobiledevice/lockdown.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct IbisAfcDevice {
    char *udid;
    char *name;
} IbisAfcDevice;

typedef struct IbisAfcStat {
    uint64_t size;
    uint64_t mtime_secs;
    uint64_t mtime_ns;
    int is_dir;
    int is_reg;
} IbisAfcStat;

typedef struct IbisAfcSession {
    idevice_t device;
    afc_client_t afc;
} IbisAfcSession;

static char *ibis_strdup_safe(const char *s) {
    if (!s) {
        return NULL;
    }
    size_t len = strlen(s);
    char *copy = (char *)malloc(len + 1);
    if (!copy) {
        return NULL;
    }
    memcpy(copy, s, len + 1);
    return copy;
}

static void set_error(char **out_err, const char *msg) {
    if (!out_err) {
        return;
    }
    *out_err = ibis_strdup_safe(msg ? msg : "Unknown AFC error");
}

static void set_lockdown_error(char **out_err, lockdownd_error_t err) {
    switch (err) {
        case LOCKDOWN_E_PASSWORD_PROTECTED:
        case LOCKDOWN_E_PAIRING_DIALOG_RESPONSE_PENDING:
        case LOCKDOWN_E_USER_DENIED_PAIRING:
        case LOCKDOWN_E_PAIRING_FAILED:
        case LOCKDOWN_E_MISSING_PAIR_RECORD:
        case LOCKDOWN_E_INVALID_PAIR_RECORD:
        case LOCKDOWN_E_INVALID_HOST_ID:
        case LOCKDOWN_E_ESCROW_LOCKED:
            set_error(out_err, "Unlock your iPhone and tap Trust This Computer, then try again.");
            break;
        default: {
            char buf[256];
            snprintf(buf, sizeof(buf), "Could not connect to iPhone (lockdown error %d).", (int)err);
            set_error(out_err, buf);
            break;
        }
    }
}

void ibis_afc_free_string(char *s) {
    free(s);
}

void ibis_afc_free_devices(IbisAfcDevice *devices, size_t count) {
    if (!devices) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(devices[i].udid);
        free(devices[i].name);
    }
    free(devices);
}

void ibis_afc_free_dir(char **entries, size_t count) {
    if (!entries) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(entries[i]);
    }
    free(entries);
}

#include <pthread.h>

#include <time.h>

#define IBIS_NAME_CACHE_SIZE 16
#define IBIS_NAME_CACHE_TTL_SECS 60
static pthread_mutex_t ibis_name_cache_mu = PTHREAD_MUTEX_INITIALIZER;
static struct {
    char udid[128];
    char name[128];
    time_t fetched_at;
    int used;
} ibis_name_cache[IBIS_NAME_CACHE_SIZE];
static size_t ibis_name_cache_next = 0;

static time_t ibis_monotonic_secs(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
        return ts.tv_sec;
    }
    return time(NULL);
}

static char *query_device_name(const char *udid) {
    time_t now = ibis_monotonic_secs();
    if (udid && udid[0] != '\0') {
        pthread_mutex_lock(&ibis_name_cache_mu);
        for (size_t i = 0; i < IBIS_NAME_CACHE_SIZE; i++) {
            if (ibis_name_cache[i].used &&
                strcmp(ibis_name_cache[i].udid, udid) == 0 &&
                (now - ibis_name_cache[i].fetched_at) < IBIS_NAME_CACHE_TTL_SECS) {
                char *hit = ibis_strdup_safe(ibis_name_cache[i].name);
                pthread_mutex_unlock(&ibis_name_cache_mu);
                return hit;
            }
        }
        pthread_mutex_unlock(&ibis_name_cache_mu);
    }

    idevice_t dev = NULL;
    if (idevice_new_with_options(&dev, udid, IDEVICE_LOOKUP_USBMUX) != IDEVICE_E_SUCCESS || !dev) {
        return ibis_strdup_safe("iPhone / iPad");
    }
    lockdownd_client_t lockdown = NULL;
    char *name = NULL;
    if (lockdownd_client_new_with_handshake(dev, &lockdown, "ibis") == LOCKDOWN_E_SUCCESS && lockdown) {
        lockdownd_get_device_name(lockdown, &name);
        lockdownd_client_free(lockdown);
    } else if (lockdownd_client_new(dev, &lockdown, "ibis") == LOCKDOWN_E_SUCCESS && lockdown) {
        lockdownd_get_device_name(lockdown, &name);
        lockdownd_client_free(lockdown);
    }
    idevice_free(dev);
    if (name && name[0] != '\0') {
        char *copy = ibis_strdup_safe(name);
        if (udid && strlen(udid) < sizeof(ibis_name_cache[0].udid) &&
            strlen(name) < sizeof(ibis_name_cache[0].name)) {
            pthread_mutex_lock(&ibis_name_cache_mu);
            size_t slot = IBIS_NAME_CACHE_SIZE;
            for (size_t i = 0; i < IBIS_NAME_CACHE_SIZE; i++) {
                if (ibis_name_cache[i].used && strcmp(ibis_name_cache[i].udid, udid) == 0) {
                    slot = i;
                    break;
                }
            }
            if (slot == IBIS_NAME_CACHE_SIZE) {
                slot = ibis_name_cache_next++ % IBIS_NAME_CACHE_SIZE;
            }
            snprintf(ibis_name_cache[slot].udid, sizeof(ibis_name_cache[slot].udid), "%s", udid);
            snprintf(ibis_name_cache[slot].name, sizeof(ibis_name_cache[slot].name), "%s", name);
            ibis_name_cache[slot].fetched_at = ibis_monotonic_secs();
            ibis_name_cache[slot].used = 1;
            pthread_mutex_unlock(&ibis_name_cache_mu);
        }
        free(name);
        return copy;
    }
    free(name);
    return ibis_strdup_safe("iPhone / iPad");
}

int ibis_afc_list_usb_devices(IbisAfcDevice **out_devices, size_t *out_count, char **out_err) {
    if (!out_devices || !out_count) {
        set_error(out_err, "Invalid arguments");
        return -1;
    }
    *out_devices = NULL;
    *out_count = 0;

    idevice_info_t *list = NULL;
    int count = 0;
    idevice_error_t err = idevice_get_device_list_extended(&list, &count);
    if (err == IDEVICE_E_NO_DEVICE || count <= 0 || !list) {
        if (list) {
            idevice_device_list_extended_free(list);
        }
        return 0;
    }
    if (err != IDEVICE_E_SUCCESS) {
        set_error(out_err, idevice_strerror(err));
        return -1;
    }

    IbisAfcDevice *result = (IbisAfcDevice *)calloc((size_t)count, sizeof(IbisAfcDevice));
    if (!result) {
        idevice_device_list_extended_free(list);
        set_error(out_err, "Out of memory");
        return -1;
    }

    size_t out_len = 0;
    for (int i = 0; i < count; i++) {
        if (!list[i] || !list[i]->udid || list[i]->conn_type != CONNECTION_USBMUXD) {
            continue;
        }
        int duplicate = 0;
        for (size_t j = 0; j < out_len; j++) {
            if (strcmp(result[j].udid, list[i]->udid) == 0) {
                duplicate = 1;
                break;
            }
        }
        if (duplicate) {
            continue;
        }
        char *udid_copy = ibis_strdup_safe(list[i]->udid);
        char *name_copy = query_device_name(list[i]->udid);
        if (!udid_copy || !name_copy) {
            free(udid_copy);
            free(name_copy);
            ibis_afc_free_devices(result, out_len);
            idevice_device_list_extended_free(list);
            set_error(out_err, "Out of memory");
            return -1;
        }
        result[out_len].udid = udid_copy;
        result[out_len].name = name_copy;
        out_len++;
    }

    idevice_device_list_extended_free(list);
    if (out_len == 0) {
        free(result);
        return 0;
    }
    *out_devices = result;
    *out_count = out_len;
    return 0;
}

IbisAfcSession *ibis_afc_connect(const char *udid, char **out_err) {
    if (!udid || udid[0] == '\0') {
        set_error(out_err, "Missing iPhone device identifier");
        return NULL;
    }

    idevice_t dev = NULL;
    idevice_error_t derr = idevice_new_with_options(&dev, udid, IDEVICE_LOOKUP_USBMUX);
    if (derr != IDEVICE_E_SUCCESS || !dev) {
        set_error(out_err, "iPhone is no longer connected. Reconnect it via USB and try again.");
        return NULL;
    }

    lockdownd_client_t lockdown = NULL;
    lockdownd_error_t lerr = lockdownd_client_new_with_handshake(dev, &lockdown, "ibis");
    if (lerr != LOCKDOWN_E_SUCCESS || !lockdown) {
        idevice_free(dev);
        set_lockdown_error(out_err, lerr);
        return NULL;
    }

    lockdownd_service_descriptor_t service = NULL;
    lerr = lockdownd_start_service(lockdown, AFC_SERVICE_NAME, &service);
    lockdownd_client_free(lockdown);
    if (lerr != LOCKDOWN_E_SUCCESS || !service || service->port == 0) {
        if (service) {
            lockdownd_service_descriptor_free(service);
        }
        idevice_free(dev);
        set_lockdown_error(out_err, lerr);
        return NULL;
    }

    afc_client_t afc = NULL;
    afc_error_t aerr = afc_client_new(dev, service, &afc);
    lockdownd_service_descriptor_free(service);
    if (aerr != AFC_E_SUCCESS || !afc) {
        idevice_free(dev);
        set_error(out_err, afc_strerror(aerr));
        return NULL;
    }

    IbisAfcSession *session = (IbisAfcSession *)calloc(1, sizeof(IbisAfcSession));
    if (!session) {
        afc_client_free(afc);
        idevice_free(dev);
        set_error(out_err, "Out of memory");
        return NULL;
    }
    session->device = dev;
    session->afc = afc;
    return session;
}

void ibis_afc_disconnect(IbisAfcSession *session) {
    if (!session) {
        return;
    }
    if (session->afc) {
        afc_client_free(session->afc);
    }
    if (session->device) {
        idevice_free(session->device);
    }
    free(session);
}

int ibis_afc_read_dir(
    IbisAfcSession *session,
    const char *path,
    char ***out_entries,
    size_t *out_count,
    char **out_err
) {
    if (!session || !session->afc || !path || !out_entries || !out_count) {
        set_error(out_err, "Invalid AFC read_dir arguments");
        return -1;
    }
    *out_entries = NULL;
    *out_count = 0;

    char **dir_info = NULL;
    afc_error_t err = afc_read_directory(session->afc, path, &dir_info);
    if (err != AFC_E_SUCCESS) {
        if (dir_info) {
            afc_dictionary_free(dir_info);
        }
        set_error(out_err, afc_strerror(err));
        return -1;
    }
    if (!dir_info) {
        return 0;
    }

    size_t total = 0;
    while (dir_info[total]) {
        total++;
    }
    char **result = (char **)calloc(total > 0 ? total : 1, sizeof(char *));
    if (!result) {
        afc_dictionary_free(dir_info);
        set_error(out_err, "Out of memory");
        return -1;
    }
    size_t out_len = 0;
    for (size_t i = 0; i < total; i++) {
        if (strcmp(dir_info[i], ".") == 0 || strcmp(dir_info[i], "..") == 0) {
            continue;
        }
        char *copy = ibis_strdup_safe(dir_info[i]);
        if (!copy) {
            ibis_afc_free_dir(result, out_len);
            afc_dictionary_free(dir_info);
            set_error(out_err, "Out of memory");
            return -1;
        }
        result[out_len++] = copy;
    }
    afc_dictionary_free(dir_info);
    if (out_len == 0) {
        free(result);
        return 0;
    }
    *out_entries = result;
    *out_count = out_len;
    return 0;
}

int ibis_afc_stat(
    IbisAfcSession *session,
    const char *path,
    IbisAfcStat *out_stat,
    char **out_err
) {
    if (!session || !session->afc || !path || !out_stat) {
        set_error(out_err, "Invalid AFC stat arguments");
        return -1;
    }
    memset(out_stat, 0, sizeof(*out_stat));

    char **info = NULL;
    afc_error_t err = afc_get_file_info(session->afc, path, &info);
    if (err != AFC_E_SUCCESS || !info) {
        if (info) {
            afc_dictionary_free(info);
        }
        set_error(out_err, afc_strerror(err));
        return err == AFC_E_OBJECT_NOT_FOUND ? -2 : -1;
    }

    for (size_t i = 0; info[i] && info[i + 1]; i += 2) {
        const char *key = info[i];
        const char *val = info[i + 1];
        if (strcmp(key, "st_ifmt") == 0) {
            if (strcmp(val, "S_IFDIR") == 0) {
                out_stat->is_dir = 1;
            } else if (strcmp(val, "S_IFREG") == 0) {
                out_stat->is_reg = 1;
            }
        } else if (strcmp(key, "st_size") == 0) {
            out_stat->size = strtoull(val, NULL, 10);
        } else if (strcmp(key, "st_mtime") == 0) {
            uint64_t raw = strtoull(val, NULL, 10);
            out_stat->mtime_ns = raw;
            if (raw >= 100000000000ULL) {
                out_stat->mtime_secs = raw / 1000000000ULL;
            } else {
                out_stat->mtime_secs = raw;
            }
        }
    }
    afc_dictionary_free(info);
    return 0;
}

int ibis_afc_open_read(
    IbisAfcSession *session,
    const char *path,
    uint64_t *out_handle,
    char **out_err
) {
    if (!session || !session->afc || !path || !out_handle) {
        set_error(out_err, "Invalid AFC open arguments");
        return -1;
    }
    uint64_t handle = 0;
    afc_error_t err = afc_file_open(session->afc, path, AFC_FOPEN_RDONLY, &handle);
    if (err != AFC_E_SUCCESS) {
        set_error(out_err, afc_strerror(err));
        return -1;
    }
    *out_handle = handle;
    return 0;
}

int ibis_afc_read(
    IbisAfcSession *session,
    uint64_t handle,
    uint8_t *buf,
    uint32_t len,
    uint32_t *out_read,
    char **out_err
) {
    if (!session || !session->afc || !buf || !out_read) {
        set_error(out_err, "Invalid AFC read arguments");
        return -1;
    }
    uint32_t bytes_read = 0;
    afc_error_t err = afc_file_read(session->afc, handle, (char *)buf, len, &bytes_read);
    if (err != AFC_E_SUCCESS) {
        set_error(out_err, afc_strerror(err));
        return -1;
    }
    *out_read = bytes_read;
    return 0;
}

void ibis_afc_close(IbisAfcSession *session, uint64_t handle) {
    if (!session || !session->afc) {
        return;
    }
    afc_file_close(session->afc, handle);
}
