/* macOS USB camera (PTP/MTP) bridge using Apple's ImageCaptureCore.framework. */
#import <Foundation/Foundation.h>
#import <ImageCaptureCore/ImageCaptureCore.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int (*IbisCancelFn)(void *ctx);
typedef void (*IbisProgressFn)(uint64_t current, uint64_t total, void *ctx);
typedef void (*IbisScanProgressFn)(size_t count, const char *folder, void *ctx);
typedef void (*IbisMediaItemFn)(
    const char *file_id,
    const char *name,
    uint64_t size,
    uint64_t modified_secs,
    int is_video,
    void *ctx
);

typedef struct IbisICDevice {
    char *uuid;
    char *name;
    char *serial;
    int usb_vendor_id;
} IbisICDevice;

static char *ibis_strdup_ns(NSString *str) {
    if (!str) {
        return strdup("");
    }
    const char *utf8 = [str UTF8String];
    return strdup(utf8 ? utf8 : "");
}

static void set_ic_error(char **out_err, NSString *msg) {
    if (!out_err) {
        return;
    }
    *out_err = ibis_strdup_ns(msg ? msg : @"Unknown ImageCaptureCore error");
}

void ibis_ic_free_string(char *s) {
    free(s);
}

void ibis_ic_free_bytes(uint8_t *buf) {
    free(buf);
}

void ibis_ic_free_devices(IbisICDevice *devices, size_t count) {
    if (!devices) {
        return;
    }
    for (size_t i = 0; i < count; i++) {
        free(devices[i].uuid);
        free(devices[i].name);
        free(devices[i].serial);
    }
    free(devices);
}

static NSString *device_identifier(ICDevice *device) {
    if (device.UUIDString.length > 0) {
        return device.UUIDString;
    }
    if (device.persistentIDString.length > 0) {
        return device.persistentIDString;
    }
    return [NSString stringWithFormat:@"ic-%p", (void *)device];
}

static NSString *file_identifier(ICCameraFile *file, NSUInteger index) {
    unsigned int handle = file.ptpObjectHandle;
    NSString *folder = file.parentFolder.name ?: @"DCIM";
    NSString *name = file.name ?: @"media";
    if (handle != 0) {
        return [NSString stringWithFormat:@"%u/%@/%@", handle, folder, name];
    }
    return [NSString stringWithFormat:@"idx%lu/%@/%@", (unsigned long)index, folder, name];
}

static BOOL is_apple_mobile_ic_device(ICDevice *device) {
    // Apple does not make standalone non-iOS PTP cameras; exclude every Apple USB PTP device
    // unconditionally so custom-named or unlocked iPhones/iPads can never bypass AFC + Photos.sqlite.
    if (device.usbVendorID == 0x05ac) {
        return YES;
    }
    if ([device isKindOfClass:[ICCameraDevice class]]) {
        ICCameraDevice *cam = (ICCameraDevice *)device;
        if (cam.accessRestrictedAppleDevice) {
            return YES;
        }
    }
    NSString *name = device.name ?: @"";
    if ([name rangeOfString:@"iPhone" options:NSCaseInsensitiveSearch].location != NSNotFound ||
        [name rangeOfString:@"iPad" options:NSCaseInsensitiveSearch].location != NSNotFound ||
        [name rangeOfString:@"iPod" options:NSCaseInsensitiveSearch].location != NSNotFound) {
        return YES;
    }
    return NO;
}

static BOOL wait_semaphore_cancellable(
    dispatch_semaphore_t sem,
    double timeout_secs,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    BOOL *out_cancelled
) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:timeout_secs];
    while (YES) {
        if (cancel_fn && cancel_fn(cancel_ctx)) {
            if (out_cancelled) {
                *out_cancelled = YES;
            }
            return NO;
        }
        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 50 * NSEC_PER_MSEC)) == 0) {
            return YES;
        }
        if ([NSThread isMainThread]) {
            [[NSRunLoop currentRunLoop]
                runMode:NSDefaultRunLoopMode
             beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
        }
        if ([[NSDate date] compare:deadline] != NSOrderedAscending) {
            return NO;
        }
    }
}

@interface IbisCameraSession : NSObject <ICCameraDeviceDelegate>
@property (nonatomic, strong) ICCameraDevice *device;
@property (nonatomic, strong) NSLock *lock;
@property (nonatomic, assign) BOOL sessionOpen;
@property (nonatomic, assign) BOOL catalogReady;
@property (nonatomic, strong) NSError *lastError;
@property (nonatomic, strong) dispatch_semaphore_t openSem;
@property (nonatomic, strong) dispatch_semaphore_t catalogSem;
@property (nonatomic, strong) NSMutableDictionary<NSString *, ICCameraFile *> *filesById;
@property (nonatomic, assign) size_t discoveredCount;
@end

@implementation IbisCameraSession

- (instancetype)initWithDevice:(ICCameraDevice *)device {
    self = [super init];
    if (self) {
        _device = device;
        _lock = [[NSLock alloc] init];
        _openSem = dispatch_semaphore_create(0);
        _catalogSem = dispatch_semaphore_create(0);
        _filesById = [[NSMutableDictionary alloc] init];
        device.delegate = self;
    }
    return self;
}

- (void)device:(ICDevice *)device didOpenSessionWithError:(NSError *)error {
    (void)device;
    [self.lock lock];
    if (error) {
        self.lastError = error;
    } else {
        self.sessionOpen = YES;
    }
    [self.lock unlock];
    dispatch_semaphore_signal(self.openSem);
}

- (void)device:(ICDevice *)device didCloseSessionWithError:(NSError *)error {
    (void)device;
    (void)error;
    [self.lock lock];
    self.sessionOpen = NO;
    self.catalogReady = NO;
    [self.filesById removeAllObjects];
    [self.lock unlock];
}

- (void)didRemoveDevice:(ICDevice *)device {
    (void)device;
    [self.lock lock];
    self.sessionOpen = NO;
    self.catalogReady = NO;
    self.lastError = [NSError errorWithDomain:@"IbisIC"
                                         code:-1
                                     userInfo:@{NSLocalizedDescriptionKey: @"Camera was disconnected."}];
    [self.filesById removeAllObjects];
    [self.lock unlock];
    dispatch_semaphore_signal(self.openSem);
    dispatch_semaphore_signal(self.catalogSem);
}

- (void)device:(ICDevice *)device didEncounterError:(NSError *)error {
    (void)device;
    if (!error) {
        return;
    }
    [self.lock lock];
    self.lastError = error;
    [self.lock unlock];
}

- (void)cameraDevice:(ICCameraDevice *)camera didAddItems:(NSArray<ICCameraItem *> *)items {
    (void)camera;
    [self.lock lock];
    for (ICCameraItem *item in items) {
        if ([item isKindOfClass:[ICCameraFile class]]) {
            self.discoveredCount += 1;
        }
    }
    [self.lock unlock];
}

- (void)cameraDevice:(ICCameraDevice *)camera didRemoveItems:(NSArray<ICCameraItem *> *)items {
    (void)camera;
    (void)items;
}

- (void)cameraDevice:(ICCameraDevice *)camera didRenameItems:(NSArray<ICCameraItem *> *)items {
    (void)camera;
    (void)items;
}

- (void)cameraDevice:(ICCameraDevice *)camera
    didReceiveThumbnail:(CGImageRef)thumbnail
                forItem:(ICCameraItem *)item
                  error:(NSError *)error {
    (void)camera;
    (void)thumbnail;
    (void)item;
    (void)error;
}

- (void)cameraDevice:(ICCameraDevice *)camera
    didReceiveMetadata:(NSDictionary *)metadata
               forItem:(ICCameraItem *)item
                 error:(NSError *)error {
    (void)camera;
    (void)metadata;
    (void)item;
    (void)error;
}

- (void)cameraDevice:(ICCameraDevice *)camera didReceivePTPEvent:(NSData *)eventData {
    (void)camera;
    (void)eventData;
}

- (void)deviceDidBecomeReadyWithCompleteContentCatalog:(ICCameraDevice *)device {
    (void)device;
    [self.lock lock];
    self.catalogReady = YES;
    [self.lock unlock];
    dispatch_semaphore_signal(self.catalogSem);
}

- (void)cameraDeviceDidChangeCapability:(ICCameraDevice *)camera {
    (void)camera;
}

- (void)cameraDeviceDidRemoveAccessRestriction:(ICDevice *)device {
    (void)device;
}

- (void)cameraDeviceDidEnableAccessRestriction:(ICDevice *)device {
    (void)device;
}

- (BOOL)cameraDevice:(ICCameraDevice *)cameraDevice shouldGetThumbnailOfItem:(ICCameraItem *)item {
    (void)cameraDevice;
    (void)item;
    return YES;
}

- (BOOL)cameraDevice:(ICCameraDevice *)cameraDevice shouldGetMetadataOfItem:(ICCameraItem *)item {
    (void)cameraDevice;
    (void)item;
    return NO;
}

@end

@interface IbisICManager : NSObject <ICDeviceBrowserDelegate>
@property (nonatomic, strong) ICDeviceBrowser *browser;
@property (nonatomic, strong) NSLock *lock;
@property (nonatomic, assign) BOOL started;
@property (nonatomic, assign) BOOL enumerated;
@property (nonatomic, strong) dispatch_semaphore_t enumSem;
@property (nonatomic, strong) NSMutableDictionary<NSString *, ICCameraDevice *> *cameras;
@property (nonatomic, strong) NSMutableDictionary<NSString *, IbisCameraSession *> *sessions;
@end

@implementation IbisICManager

+ (instancetype)shared {
    static IbisICManager *instance = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        instance = [[IbisICManager alloc] init];
    });
    return instance;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = [[NSLock alloc] init];
        _enumSem = dispatch_semaphore_create(0);
        _cameras = [[NSMutableDictionary alloc] init];
        _sessions = [[NSMutableDictionary alloc] init];
    }
    return self;
}

- (void)ensureStarted {
    BOOL shouldStart = NO;
    [self.lock lock];
    if (!self.started) {
        self.started = YES;
        shouldStart = YES;
    }
    [self.lock unlock];

    if (shouldStart) {
        void (^startBlock)(void) = ^{
            ICDeviceBrowser *browser = [[ICDeviceBrowser alloc] init];
            browser.delegate = self;
            browser.browsedDeviceTypeMask =
                (ICDeviceTypeMask)(ICDeviceTypeMaskCamera | ICDeviceLocationTypeMaskLocal);
            [self.lock lock];
            self.browser = browser;
            [self.lock unlock];
            [browser start];
        };
        if ([NSThread isMainThread]) {
            startBlock();
        } else {
            dispatch_async(dispatch_get_main_queue(), startBlock);
        }
    }

    [self.lock lock];
    BOOL ready = self.enumerated;
    [self.lock unlock];
    if (!ready) {
        wait_semaphore_cancellable(self.enumSem, 1.5, NULL, NULL, NULL);
    }
}

- (void)deviceBrowser:(ICDeviceBrowser *)browser
         didAddDevice:(ICDevice *)device
           moreComing:(BOOL)moreComing {
    (void)browser;
    if ([device isKindOfClass:[ICCameraDevice class]]) {
        ICCameraDevice *cam = (ICCameraDevice *)device;
        NSString *uuid = device_identifier(cam);
        [self.lock lock];
        self.cameras[uuid] = cam;
        [self.lock unlock];
    }
    if (!moreComing) {
        [self.lock lock];
        self.enumerated = YES;
        [self.lock unlock];
        dispatch_semaphore_signal(self.enumSem);
    }
}

- (void)deviceBrowser:(ICDeviceBrowser *)browser
      didRemoveDevice:(ICDevice *)device
            moreGoing:(BOOL)moreGoing {
    (void)browser;
    (void)moreGoing;
    NSString *uuid = device_identifier(device);
    [self.lock lock];
    [self.cameras removeObjectForKey:uuid];
    IbisCameraSession *session = self.sessions[uuid];
    [self.sessions removeObjectForKey:uuid];
    [self.lock unlock];
    if (session) {
        [session didRemoveDevice:device];
    }
}

- (void)deviceBrowserDidEnumerateLocalDevices:(ICDeviceBrowser *)browser {
    (void)browser;
    [self.lock lock];
    self.enumerated = YES;
    [self.lock unlock];
    dispatch_semaphore_signal(self.enumSem);
}

- (IbisCameraSession *)openReadySessionForUUID:(NSString *)uuid
                                      cancelFn:(IbisCancelFn)cancel_fn
                                     cancelCtx:(void *)cancel_ctx
                                scanProgressFn:(IbisScanProgressFn)scan_progress_fn
                               scanProgressCtx:(void *)scan_progress_ctx
                                         error:(char **)out_err {
    [self ensureStarted];

    [self.lock lock];
    ICCameraDevice *cam = self.cameras[uuid];
    IbisCameraSession *session = self.sessions[uuid];
    if (cam && !session) {
        session = [[IbisCameraSession alloc] initWithDevice:cam];
        self.sessions[uuid] = session;
    }
    [self.lock unlock];

    if (!cam || !session) {
        set_ic_error(out_err, @"Camera is no longer connected. Reconnect it via USB and try again.");
        return nil;
    }

    [session.lock lock];
    BOOL alreadyOpen = session.sessionOpen;
    BOOL alreadyReady = session.catalogReady;
    session.lastError = nil;
    [session.lock unlock];

    if (!alreadyOpen) {
        void (^openBlock)(void) = ^{
            [cam requestOpenSession];
        };
        if ([NSThread isMainThread]) {
            openBlock();
        } else {
            dispatch_async(dispatch_get_main_queue(), openBlock);
        }
        BOOL cancelled = NO;
        BOOL signaled = wait_semaphore_cancellable(session.openSem, 15.0, cancel_fn, cancel_ctx, &cancelled);
        if (cancelled) {
            set_ic_error(out_err, @"Canceled");
            return nil;
        }
        [session.lock lock];
        BOOL openOk = session.sessionOpen;
        NSError *err = session.lastError;
        [session.lock unlock];
        if (!signaled || !openOk) {
            set_ic_error(
                out_err,
                err ? err.localizedDescription
                    : @"Could not open camera session. Ensure the camera is awake and in USB/PTP transfer mode."
            );
            return nil;
        }
    }

    if (!alreadyReady) {
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:30.0];
        size_t lastReported = (size_t)-1;
        BOOL timedOut = NO;
        while (YES) {
            if (cancel_fn && cancel_fn(cancel_ctx)) {
                set_ic_error(out_err, @"Canceled");
                return nil;
            }
            [session.lock lock];
            BOOL ready = session.catalogReady;
            size_t count = session.discoveredCount;
            NSError *err = session.lastError;
            [session.lock unlock];
            if (scan_progress_fn && count != lastReported) {
                lastReported = count;
                scan_progress_fn(count, "Camera", scan_progress_ctx);
            }
            if (err) {
                set_ic_error(out_err, err.localizedDescription);
                return nil;
            }
            if (ready) {
                break;
            }
            if (dispatch_semaphore_wait(session.catalogSem, dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC)) == 0) {
                // Re-verify under lock whether wake was catalog completion vs disconnect/error.
                continue;
            }
            if ([NSThread isMainThread]) {
                [[NSRunLoop currentRunLoop]
                    runMode:NSDefaultRunLoopMode
                 beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
            }
            if ([[NSDate date] compare:deadline] != NSOrderedAscending) {
                timedOut = YES;
                break;
            }
        }
        [session.lock lock];
        BOOL ready = session.catalogReady;
        NSError *err = session.lastError;
        [session.lock unlock];
        if (err) {
            set_ic_error(out_err, err.localizedDescription);
            return nil;
        }
        if (!ready) {
            set_ic_error(
                out_err,
                timedOut
                    ? @"Timed out waiting for camera catalog. Ensure the camera is awake and try again."
                    : @"Camera disconnected while reading catalog."
            );
            return nil;
        }
    }

    return session;
}

@end

int ibis_ic_list_cameras(IbisICDevice **out_devices, size_t *out_count, char **out_err) {
    @autoreleasepool {
        if (!out_devices || !out_count) {
            set_ic_error(out_err, @"Invalid arguments");
            return -1;
        }
        *out_devices = NULL;
        *out_count = 0;

        IbisICManager *mgr = [IbisICManager shared];
        [mgr ensureStarted];

        [mgr.lock lock];
        NSArray<ICCameraDevice *> *all = [mgr.cameras allValues];
        [mgr.lock unlock];

        if (all.count == 0) {
            return 0;
        }

        IbisICDevice *result = (IbisICDevice *)calloc(all.count, sizeof(IbisICDevice));
        if (!result) {
            set_ic_error(out_err, @"Out of memory");
            return -1;
        }

        size_t out_len = 0;
        for (ICCameraDevice *cam in all) {
            // Mass storage volumes (SD cards / USB sticks) are handled directly via /Volumes.
            if ([cam.transportType isEqualToString:ICTransportTypeMassStorage]) {
                continue;
            }
            // Apple iPhones/iPads are handled via the AFC backend for Photos.sqlite privacy parity.
            if (is_apple_mobile_ic_device(cam)) {
                continue;
            }
            NSString *uuid = device_identifier(cam);
            NSString *name = cam.name.length > 0 ? cam.name : @"USB Camera";
            NSString *serial = cam.serialNumberString ?: @"";
            result[out_len].uuid = ibis_strdup_ns(uuid);
            result[out_len].name = ibis_strdup_ns(name);
            result[out_len].serial = ibis_strdup_ns(serial);
            result[out_len].usb_vendor_id = cam.usbVendorID;
            out_len++;
        }

        if (out_len == 0) {
            free(result);
            return 0;
        }
        *out_devices = result;
        *out_count = out_len;
        return 0;
    }
}

int ibis_ic_list_media(
    const char *uuid_cstr,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    IbisScanProgressFn scan_progress_fn,
    void *scan_progress_ctx,
    IbisMediaItemFn item_cb,
    void *item_ctx,
    char **out_err
) {
    @autoreleasepool {
        if (!uuid_cstr || !item_cb) {
            set_ic_error(out_err, @"Invalid camera listing arguments");
            return -1;
        }
        NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
        IbisICManager *mgr = [IbisICManager shared];
        IbisCameraSession *session = [mgr openReadySessionForUUID:uuid
                                                         cancelFn:cancel_fn
                                                        cancelCtx:cancel_ctx
                                                   scanProgressFn:scan_progress_fn
                                                  scanProgressCtx:scan_progress_ctx
                                                            error:out_err];
        if (!session) {
            return -1;
        }

        NSArray<ICCameraItem *> *mediaFiles = [session.device.mediaFiles copy] ?: @[];
        NSMutableDictionary<NSString *, ICCameraFile *> *map =
            [[NSMutableDictionary alloc] initWithCapacity:mediaFiles.count];

        NSUInteger idx = 0;
        for (ICCameraItem *item in mediaFiles) {
            if (cancel_fn && cancel_fn(cancel_ctx)) {
                set_ic_error(out_err, @"Canceled");
                return -1;
            }
            if (![item isKindOfClass:[ICCameraFile class]]) {
                idx++;
                continue;
            }
            ICCameraFile *file = (ICCameraFile *)item;
            NSString *name = file.name;
            if (name.length == 0 || [name hasPrefix:@"."]) {
                idx++;
                continue;
            }
            NSString *fid = file_identifier(file, idx);
            map[fid] = file;

            NSDate *dt = file.exifCreationDate ?: file.fileModificationDate ?: file.modificationDate ?: file.creationDate;
            NSTimeInterval ts = dt ? [dt timeIntervalSince1970] : 0.0;
            uint64_t modified = ts > 0.0 ? (uint64_t)ts : 0;
            uint64_t size = file.fileSize > 0 ? (uint64_t)file.fileSize : 0;

            int is_video = 0;
            if (file.UTI.length > 0) {
                if (@available(macOS 11.0, *)) {
                    UTType *ut = [UTType typeWithIdentifier:file.UTI];
                    if (ut && ([ut conformsToType:UTTypeMovie] || [ut conformsToType:UTTypeVideo])) {
                        is_video = 1;
                    }
                }
            }

            item_cb(
                [fid UTF8String],
                [name UTF8String],
                size,
                modified,
                is_video,
                item_ctx
            );
            idx++;
        }

        [session.lock lock];
        session.filesById = map;
        [session.lock unlock];
        return 0;
    }
}

static ICCameraFile *resolve_camera_file(
    const char *uuid_cstr,
    const char *file_id_cstr,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    char **out_err
) {
    NSString *uuid = [NSString stringWithUTF8String:uuid_cstr];
    NSString *fid = [NSString stringWithUTF8String:file_id_cstr];
    IbisICManager *mgr = [IbisICManager shared];
    IbisCameraSession *session = [mgr openReadySessionForUUID:uuid
                                                     cancelFn:cancel_fn
                                                    cancelCtx:cancel_ctx
                                               scanProgressFn:NULL
                                              scanProgressCtx:NULL
                                                        error:out_err];
    if (!session) {
        return nil;
    }

    [session.lock lock];
    ICCameraFile *file = session.filesById[fid];
    [session.lock unlock];
    if (file) {
        return file;
    }

    // Re-index mediaFiles if the session was freshly reopened.
    NSArray<ICCameraItem *> *mediaFiles = [session.device.mediaFiles copy] ?: @[];
    NSMutableDictionary<NSString *, ICCameraFile *> *map =
        [[NSMutableDictionary alloc] initWithCapacity:mediaFiles.count];
    NSUInteger idx = 0;
    for (ICCameraItem *item in mediaFiles) {
        if ([item isKindOfClass:[ICCameraFile class]]) {
            ICCameraFile *f = (ICCameraFile *)item;
            map[file_identifier(f, idx)] = f;
        }
        idx++;
    }
    [session.lock lock];
    session.filesById = map;
    file = map[fid];
    [session.lock unlock];

    if (!file) {
        set_ic_error(out_err, @"File is no longer available on the camera.");
    }
    return file;
}

int ibis_ic_read_thumbnail(
    const char *uuid_cstr,
    const char *file_id_cstr,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    uint8_t **out_bytes,
    size_t *out_len,
    char **out_err
) {
    @autoreleasepool {
        if (!uuid_cstr || !file_id_cstr || !out_bytes || !out_len) {
            set_ic_error(out_err, @"Invalid thumbnail arguments");
            return -1;
        }
        *out_bytes = NULL;
        *out_len = 0;

        ICCameraFile *file = resolve_camera_file(uuid_cstr, file_id_cstr, cancel_fn, cancel_ctx, out_err);
        if (!file) {
            return -1;
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block NSData *thumbData = nil;
        __block NSError *thumbErr = nil;

        [file requestThumbnailDataWithOptions:nil
                                   completion:^(NSData *data, NSError *error) {
            thumbData = data;
            thumbErr = error;
            dispatch_semaphore_signal(sem);
        }];

        BOOL cancelled = NO;
        BOOL signaled = wait_semaphore_cancellable(sem, 10.0, cancel_fn, cancel_ctx, &cancelled);
        if (cancelled) {
            set_ic_error(out_err, @"Canceled");
            return -1;
        }
        if (!signaled) {
            // Do not inspect completion-owned __block variables after a timeout.
            return 0;
        }
        if (!thumbData || thumbData.length == 0) {
            if (thumbErr) {
                set_ic_error(out_err, thumbErr.localizedDescription);
            }
            return 0; // No thumbnail available (not a hard error).
        }
        if (thumbData.length > 16 * 1024 * 1024) {
            set_ic_error(out_err, @"Camera preview is too large");
            return -1;
        }
        uint8_t *copy = (uint8_t *)malloc(thumbData.length);
        if (!copy) {
            set_ic_error(out_err, @"Out of memory");
            return -1;
        }
        memcpy(copy, thumbData.bytes, thumbData.length);
        *out_bytes = copy;
        *out_len = thumbData.length;
        return 0;
    }
}

static int download_file_fallback(
    ICCameraFile *file,
    const char *dest_path_cstr,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    IbisProgressFn progress_cb,
    void *progress_ctx,
    char **out_err
) {
    NSString *destPath = [NSString stringWithUTF8String:dest_path_cstr];
    NSURL *destURL = [NSURL fileURLWithPath:destPath];
    NSURL *dirURL = [destURL URLByDeletingLastPathComponent];
    NSString *fileName = [destURL lastPathComponent];
    uint64_t total = file.fileSize > 0 ? (uint64_t)file.fileSize : 0;

    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block NSError *dlErr = nil;
    __block NSString *savedName = nil;

    NSDictionary<ICDownloadOption, id> *opts = @{
        ICDownloadsDirectoryURL: dirURL,
        ICSaveAsFilename: fileName,
        ICOverwrite: @YES,
    };
    NSProgress *progress = [file requestDownloadWithOptions:opts
                                                 completion:^(NSString *filename, NSError *error) {
        savedName = filename;
        dlErr = error;
        dispatch_semaphore_signal(sem);
    }];

    while (YES) {
        if (cancel_fn && cancel_fn(cancel_ctx)) {
            [progress cancel];
            set_ic_error(out_err, @"Canceled");
            return -2;
        }
        if (progress && progress_cb && total > 0) {
            uint64_t cur = (uint64_t)(progress.fractionCompleted * (double)total);
            progress_cb(cur, total, progress_ctx);
        }
        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC)) == 0) {
            break;
        }
        if ([NSThread isMainThread]) {
            [[NSRunLoop currentRunLoop]
                runMode:NSDefaultRunLoopMode
             beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
        }
    }

    if (dlErr) {
        set_ic_error(out_err, dlErr.localizedDescription);
        return -1;
    }

    // If ImageCapture saved under a slightly different filename inside dirURL, move it to destURL.
    if (savedName.length > 0 && ![savedName isEqualToString:fileName]) {
        NSURL *actualURL = [dirURL URLByAppendingPathComponent:savedName];
        NSFileManager *fm = [NSFileManager defaultManager];
        [fm removeItemAtURL:destURL error:nil];
        NSError *moveErr = nil;
        if (![fm moveItemAtURL:actualURL toURL:destURL error:&moveErr]) {
            set_ic_error(out_err, moveErr ? moveErr.localizedDescription : @"Failed to finalize camera download");
            return -1;
        }
    }

    if (progress_cb) {
        progress_cb(total, total, progress_ctx);
    }
    return 0;
}

int ibis_ic_copy_file(
    const char *uuid_cstr,
    const char *file_id_cstr,
    const char *dest_path_cstr,
    IbisCancelFn cancel_fn,
    void *cancel_ctx,
    IbisProgressFn progress_cb,
    void *progress_ctx,
    char **out_err
) {
    @autoreleasepool {
        if (!uuid_cstr || !file_id_cstr || !dest_path_cstr) {
            set_ic_error(out_err, @"Invalid camera copy arguments");
            return -1;
        }

        ICCameraFile *file = resolve_camera_file(uuid_cstr, file_id_cstr, cancel_fn, cancel_ctx, out_err);
        if (!file) {
            if (cancel_fn && cancel_fn(cancel_ctx)) {
                return -2;
            }
            return -1;
        }

        off_t total = file.fileSize;
        if (total <= 0) {
            return download_file_fallback(
                file, dest_path_cstr, cancel_fn, cancel_ctx, progress_cb, progress_ctx, out_err
            );
        }

        FILE *out = fopen(dest_path_cstr, "wb");
        if (!out) {
            set_ic_error(out_err, @"Could not create destination file");
            return -1;
        }

        const off_t chunkSize = 512 * 1024;
        off_t offset = 0;
        while (offset < total) {
            if (cancel_fn && cancel_fn(cancel_ctx)) {
                fclose(out);
                set_ic_error(out_err, @"Canceled");
                return -2;
            }
            off_t remaining = total - offset;
            off_t toRead = remaining < chunkSize ? remaining : chunkSize;

            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block NSData *chunkData = nil;
            __block NSError *readErr = nil;

            [file requestReadDataAtOffset:offset
                                   length:toRead
                               completion:^(NSData *data, NSError *error) {
                chunkData = data;
                readErr = error;
                dispatch_semaphore_signal(sem);
            }];

            BOOL cancelled = NO;
            BOOL signaled = wait_semaphore_cancellable(sem, 30.0, cancel_fn, cancel_ctx, &cancelled);
            if (cancelled) {
                fclose(out);
                set_ic_error(out_err, @"Canceled");
                return -2;
            }
            if (!signaled) {
                fclose(out);
                // Do not inspect completion-owned __block variables after a timeout.
                if (offset == 0) {
                    return download_file_fallback(
                        file, dest_path_cstr, cancel_fn, cancel_ctx, progress_cb, progress_ctx, out_err
                    );
                }
                set_ic_error(out_err, @"Camera transfer timed out or disconnected.");
                return -1;
            }
            if (readErr || !chunkData || chunkData.length == 0) {
                fclose(out);
                // Some PTP cameras do not support GetPartialObject (offset read); fall back to full download.
                if (offset == 0) {
                    return download_file_fallback(
                        file, dest_path_cstr, cancel_fn, cancel_ctx, progress_cb, progress_ctx, out_err
                    );
                }
                set_ic_error(
                    out_err,
                    readErr ? readErr.localizedDescription : @"Camera transfer stalled or disconnected."
                );
                return -1;
            }

            if (fwrite(chunkData.bytes, 1, chunkData.length, out) != chunkData.length) {
                fclose(out);
                set_ic_error(out_err, @"Failed writing downloaded camera file");
                return -1;
            }
            offset += (off_t)chunkData.length;
            if (progress_cb) {
                progress_cb((uint64_t)offset, (uint64_t)total, progress_ctx);
            }
        }

        if (fflush(out) != 0 || fclose(out) != 0) {
            set_ic_error(out_err, @"Failed to flush downloaded camera file");
            return -1;
        }
        return 0;
    }
}
