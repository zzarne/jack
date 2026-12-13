/**********************************************************************
 * cdda_test_shim.c — a minimal file-backed "drive" for libparanoia.
 *
 * The system libparanoia (libcdda_interface) is built without CDDA_TEST,
 * so it does not export cdda_identify_test (the file-backed test drive).
 * This shim supplies that entry point: it treats a regular file as a CD
 * image, presenting a single audio track whose raw CDDA sectors are read
 * straight from the file. It is compiled against the system's public
 * <cdda_interface.h> and linked with the system libcdda_interface /
 * libcdda_paranoia libraries by build.rs.
 *
 * It mirrors upstream's test interface (interface/test_interface.c) but is
 * self-contained: cdda_identify_test performs the whole drive setup,
 * because the system cdda_open has no TEST_INTERFACE branch (built without
 * CDDA_TEST) — the drive is therefore marked opened here, and cdda_open
 * succeeds immediately instead of rejecting the interface.
 **********************************************************************/

#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L

#include <stdint.h> /* int32_t, used by <cdda_interface.h>'s TOC struct */
#include <cdda_interface.h>

#include <fcntl.h>    /* open, O_RDONLY */
#include <stdlib.h>   /* calloc, free */
#include <string.h>   /* strdup */
#include <sys/stat.h> /* stat, S_ISREG */
#include <time.h>     /* clockid_t */
#include <unistd.h>   /* lseek, pread, close */

/* libparanoia's internal per-drive state. The public header only
 * forward-declares it, but cdda_read_timed reads ->last_milliseconds, so we
 * mirror the upstream (3.10.2) layout exactly. struct sg_header is only
 * referenced as a pointer, so a forward declaration suffices.
 *
 * VERSION DEPENDENCY: this mirror is tied to libparanoia 3.10.2's private
 * layout (verified against upstream interface/cdda_interface.c + the Debian
 * patch; the Linux branch is unchanged). If a future system libparanoia
 * changes struct cdda_private_data, update this mirror — the _Static_assert
 * below catches size regressions at compile time. This code is test-seam
 * only: it is compiled solely to supply cdda_identify_test (the file-backed
 * test drive) and never affects production drive selection. */
struct sg_header;
struct cdda_private_data {
    struct sg_header *sg_hd;
    unsigned char *sg_buffer;
    clockid_t clock;
    int last_milliseconds;
};
/* LP64 layout: 2 pointers (8+8) + clockid_t (4, int) + int (4) = 24 bytes.
 * A different size means the mirrored layout drifted from the system lib. */
_Static_assert(
    sizeof(struct cdda_private_data) == 24,
    "cdda_private_data mirror drifted from libparanoia 3.10.2's private layout"
);

/* read_toc hook: one audio track spanning the whole file, plus a lead-out.
 * Returns the number of real tracks (excluding the lead-out). */
static int shim_read_toc(cdrom_drive *d) {
    long bytes = lseek(d->cdda_fd, 0, SEEK_END);
    lseek(d->cdda_fd, 0, SEEK_SET);
    long sectors = bytes / CD_FRAMESIZE_RAW;

    d->disc_toc[0].bFlags = 0x00; /* audio: 16-bit, 2-channel, 44.1kHz */
    d->disc_toc[0].bTrack = 1;
    d->disc_toc[0].dwStartSector = 0;

    d->disc_toc[1].bFlags = 0x04; /* lead-out */
    d->disc_toc[1].bTrack = 0xAA; /* CDROM_LEADOUT */
    d->disc_toc[1].dwStartSector = sectors;

    d->cd_extra = 0;
    return 1;
}

/* read_audio hook: copy `sectors` raw sectors from the file (byte offset
 * begin*CD_FRAMESIZE_RAW) into p. Records a timing value for
 * cdda_read_timed. When p is NULL this is a timing probe: nothing is
 * copied, just the sector count is returned. pread is used so concurrent
 * reads of the same image do not disturb a shared file offset. */
static long shim_read_audio(cdrom_drive *d, void *p, long begin, long sectors) {
    if (d->private_data) {
        d->private_data->last_milliseconds = (int)sectors;
    }
    if (!p) {
        return sectors; /* timing probe (buffer==NULL): nothing to copy */
    }
    long bytestotal = sectors * CD_FRAMESIZE_RAW;
    long done = 0;
    while (done < bytestotal) {
        ssize_t r = pread(d->cdda_fd, (char *)p + done, bytestotal - done,
                          begin * CD_FRAMESIZE_RAW + done);
        if (r <= 0)
            break;
        done += r;
    }
    return done / CD_FRAMESIZE_RAW;
}

/* no-op hooks */
static int shim_enable_cdda(cdrom_drive *d, int onoff) {
    (void)d;
    (void)onoff;
    return 0;
}
static int shim_set_speed(cdrom_drive *d, int speed) {
    (void)d;
    (void)speed;
    return 0;
}

cdrom_drive *cdda_identify_test(const char *filename, int messagedest,
                                char **messages) {
    struct stat st;
    int fd;
    cdrom_drive *d;

    (void)messagedest;
    (void)messages;

    if (stat(filename, &st) != 0 || !S_ISREG(st.st_mode)) {
        return NULL;
    }
    fd = open(filename, O_RDONLY);
    if (fd == -1) {
        return NULL;
    }

    d = calloc(1, sizeof(*d));
    if (!d) {
        close(fd);
        return NULL;
    }

    d->cdda_device_name = strdup(filename);
    d->ioctl_device_name = strdup(filename);
    d->drive_model = strdup("File based test interface");
    d->drive_type = -1;
    d->cdda_fd = fd;
    d->ioctl_fd = fd;
    d->interface = TEST_INTERFACE;
    d->bigendianp = -1; /* auto-detected from the data on first read */
    d->nsectors = 13;
    d->private_data = calloc(1, sizeof(struct cdda_private_data));
    if (!d->private_data) {
        /* fail closed: no private state ⇒ identification fails (the caller
         * gets NULL and treats it as an unusable image), rather than
         * continuing with a degraded drive. */
        free(d->cdda_device_name);
        free(d->ioctl_device_name);
        free(d->drive_model);
        free(d);
        close(fd);
        return NULL;
    }

    d->enable_cdda = shim_enable_cdda;
    d->read_toc = shim_read_toc;
    d->read_audio = shim_read_audio;
    d->set_speed = shim_set_speed;

    d->tracks = d->read_toc(d);
    /* The system cdda_open has no TEST_INTERFACE branch (built without
     * CDDA_TEST), so mark the drive opened here; cdda_open then succeeds
     * immediately instead of rejecting the interface. */
    d->opened = 1;

    return d;
}
