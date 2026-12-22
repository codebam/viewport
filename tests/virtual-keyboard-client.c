/* SPDX-License-Identifier: MIT
 *
 * Send one key through a virtual keyboard, the way a real one would arrive.
 *
 * The control socket's synthetic input (`input.key`, `input.pointer`) is
 * deliberately not this: `inject_key` drives chords without carrying the
 * idle-activity half of `process_input_event`, so it cannot wake a blanked
 * screen or cancel a lock delay — which is the whole of what
 * `tests/lock-delay.test.sh` needs to prove from the outside. A
 * `zwp_virtual_keyboard_v1` key goes through `process_virtual_keyboard_event`
 * into that same entry point, activity included, exactly as a physical
 * keyboard's does.
 *
 * The keymap request carries no keymap (format 2, `wl_keyboard`'s
 * `no_keymap`): Smithay only adds the device once a keymap request has been
 * accepted, and `no_keymap` means the seat's own keymap reads the keycodes,
 * so there is nothing for this client to upload and nothing for the
 * compositor to swap the seat's keymap out for.
 *
 *   virtual-keyboard-client [evdev-keycode]   press + release, then exit 0
 *   virtual-keyboard-client --hostile-keymaps
 *       send zero-length, oversized and truncated xkb_v1 keymap memfds and
 *       assert the compositor survives and keeps an accepted keymap, then
 *       exit 0
 *
 * The hostile mode is the Viewport-side regression pin for FIXES #96: a
 * client-supplied keymap fd has to be size-checked and read from a bounded
 * snapshot rather than mapped for the declared length, or a truncated file
 * faults the compositor with SIGBUS. A refused keymap request leaves the
 * device's earlier accepted keymap in place, so a `key` request after it is
 * still valid (no `no_keymap` protocol error) and a client that sends a
 * hostile keymap before any accepted one can be dropped without taking the
 * compositor with it.
 *
 * Exits 2 if the compositor does not offer the seat or the manager global,
 * 1 on any other failure.
 */
#define _GNU_SOURCE

#include <fcntl.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include <wayland-client.h>

#include "virtual-keyboard-unstable-v1-client-protocol.h"

/* wl_keyboard.keymap_format.no_keymap is 0 (xkb_v1 is 1, the only other
 * entry). Smithay rejects anything else as an unsupported format and never
 * marks the device as having a keymap, so `key` requests after it are
 * answered with a `no_keymap` protocol error and dropped — sending 2 here
 * produced exactly that, and no key ever reached the seat. */
#define KEYMAP_FORMAT_NO_KEYMAP 0
/* wl_keyboard.keymap_format.xkb_v1: the client supplies the keymap text. */
#define KEYMAP_FORMAT_XKB_V1 1

struct state {
	struct wl_seat *seat;
	struct zwp_virtual_keyboard_manager_v1 *manager;
};

static void handle_global(void *data, struct wl_registry *registry,
	uint32_t name, const char *interface, uint32_t version)
{
	struct state *state = data;

	if (strcmp(interface, wl_seat_interface.name) == 0) {
		state->seat = wl_registry_bind(registry, name,
			&wl_seat_interface, version < 5 ? version : 5);
	} else if (strcmp(interface,
			zwp_virtual_keyboard_manager_v1_interface.name) == 0) {
		state->manager = wl_registry_bind(registry, name,
			&zwp_virtual_keyboard_manager_v1_interface, 1);
	}
}

static void handle_global_remove(void *data, struct wl_registry *registry,
	uint32_t name)
{
	(void)data;
	(void)registry;
	(void)name;
}

static const struct wl_registry_listener registry_listener = {
	.global = handle_global,
	.global_remove = handle_global_remove,
};

static uint32_t now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint32_t)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

/* A memfd carrying `len` bytes of `data` (nothing when data is NULL). The
 * keymap request passes the declared size separately, so the descriptor can
 * deliberately be shorter than the declaration for the truncated case. */
static int make_keymap_fd(const char *data, size_t len)
{
	int fd = memfd_create("virtual-keyboard-keymap", MFD_CLOEXEC);
	if (fd < 0) {
		perror("memfd_create");
		return -1;
	}
	if (data != NULL && len > 0) {
		ssize_t written = write(fd, data, len);
		if (written != (ssize_t)len) {
			perror("write");
			close(fd);
			return -1;
		}
	}
	return fd;
}

static void send_key(struct zwp_virtual_keyboard_v1 *keyboard, uint32_t keycode)
{
	zwp_virtual_keyboard_v1_key(keyboard, now_ms(), keycode,
		WL_KEYBOARD_KEY_STATE_PRESSED);
	zwp_virtual_keyboard_v1_key(keyboard, now_ms(), keycode,
		WL_KEYBOARD_KEY_STATE_RELEASED);
}

static int flush_and_roundtrip(struct wl_display *display, const char *what)
{
	if (wl_display_flush(display) < 0) {
		perror("wl_display_flush");
		fprintf(stderr, "FAIL %s: could not flush\n", what);
		return 1;
	}
	if (wl_display_roundtrip(display) < 0) {
		int err = wl_display_get_error(display);
		fprintf(stderr, "FAIL %s: compositor closed or errored (%s)\n",
			what, strerror(err));
		return 1;
	}
	return 0;
}

struct hostile_keymap {
	const char *name;
	const char *data;
	size_t data_len;
	uint32_t declared_size;
};

/* The three shapes FIXES #96 had to refuse: nothing declared, a length past
 * any sane keymap, and a descriptor shorter than the length it declares. */
static const struct hostile_keymap hostile_keymaps[] = {
	{ "zero-length", NULL, 0, 0 },
	{ "oversized", NULL, 0, UINT32_MAX },
	{ "truncated", "xkb_keymap {\n", 13, 4096 },
};

/* An accepted keymap followed by hostile replacements: each request must be
 * refused without discarding the device's accepted keymap, proven by the
 * `key` requests still being accepted afterwards. */
static int replace_accepted_keymap(struct wl_display *display,
	struct zwp_virtual_keyboard_manager_v1 *manager,
	struct wl_seat *seat, uint32_t keycode)
{
	struct zwp_virtual_keyboard_v1 *keyboard =
		zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(
			manager, seat);
	int fd = make_keymap_fd(NULL, 0);
	if (fd < 0)
		return 1;
	zwp_virtual_keyboard_v1_keymap(keyboard, KEYMAP_FORMAT_NO_KEYMAP, fd, 0);
	close(fd);
	send_key(keyboard, keycode);
	if (flush_and_roundtrip(display, "baseline keymap") != 0) {
		zwp_virtual_keyboard_v1_destroy(keyboard);
		return 1;
	}

	for (size_t i = 0;
		i < sizeof(hostile_keymaps) / sizeof(hostile_keymaps[0]);
		i++) {
		const struct hostile_keymap *hostile = &hostile_keymaps[i];
		fd = make_keymap_fd(hostile->data, hostile->data_len);
		if (fd < 0) {
			zwp_virtual_keyboard_v1_destroy(keyboard);
			return 1;
		}
		zwp_virtual_keyboard_v1_keymap(keyboard,
			KEYMAP_FORMAT_XKB_V1, fd, hostile->declared_size);
		close(fd);
		send_key(keyboard, keycode);
		char what[64];
		snprintf(what, sizeof what, "hostile %s after accepted keymap",
			hostile->name);
		if (flush_and_roundtrip(display, what) != 0) {
			zwp_virtual_keyboard_v1_destroy(keyboard);
			return 1;
		}
		printf("ok   refused %s keymap and kept the accepted one\n",
			hostile->name);
	}
	zwp_virtual_keyboard_v1_destroy(keyboard);
	return 0;
}

/* A hostile keymap as the device's first request must leave the compositor
 * healthy: no device is created, the connection stays open, and a later
 * device with a real keymap works normally. */
static int hostile_keymap_first(struct wl_display *display,
	struct zwp_virtual_keyboard_manager_v1 *manager,
	struct wl_seat *seat, uint32_t keycode)
{
	struct zwp_virtual_keyboard_v1 *keyboard =
		zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(
			manager, seat);
	for (size_t i = 0;
		i < sizeof(hostile_keymaps) / sizeof(hostile_keymaps[0]);
		i++) {
		const struct hostile_keymap *hostile = &hostile_keymaps[i];
		int fd = make_keymap_fd(hostile->data, hostile->data_len);
		if (fd < 0) {
			zwp_virtual_keyboard_v1_destroy(keyboard);
			return 1;
		}
		zwp_virtual_keyboard_v1_keymap(keyboard,
			KEYMAP_FORMAT_XKB_V1, fd, hostile->declared_size);
		close(fd);
		char what[64];
		snprintf(what, sizeof what, "hostile %s before any keymap",
			hostile->name);
		if (flush_and_roundtrip(display, what) != 0) {
			zwp_virtual_keyboard_v1_destroy(keyboard);
			return 1;
		}
		printf("ok   compositor survived %s keymap before any accepted one\n",
			hostile->name);
	}
	zwp_virtual_keyboard_v1_destroy(keyboard);

	/* The device after the refusals still works end to end. */
	keyboard = zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(
		manager, seat);
	int fd = make_keymap_fd(NULL, 0);
	if (fd < 0) {
		zwp_virtual_keyboard_v1_destroy(keyboard);
		return 1;
	}
	zwp_virtual_keyboard_v1_keymap(keyboard, KEYMAP_FORMAT_NO_KEYMAP, fd, 0);
	close(fd);
	send_key(keyboard, keycode);
	if (flush_and_roundtrip(display, "keymap after hostile refusals") != 0) {
		zwp_virtual_keyboard_v1_destroy(keyboard);
		return 1;
	}
	printf("ok   a fresh virtual keyboard still works after the refusals\n");
	zwp_virtual_keyboard_v1_destroy(keyboard);
	return 0;
}

static int hostile_keymap_run(struct wl_display *display,
	struct zwp_virtual_keyboard_manager_v1 *manager,
	struct wl_seat *seat)
{
	uint32_t keycode = 30; /* evdev KEY_A */
	if (replace_accepted_keymap(display, manager, seat, keycode) != 0)
		return 1;
	if (hostile_keymap_first(display, manager, seat, keycode) != 0)
		return 1;
	return 0;
}

int main(int argc, char *argv[])
{
	/* evdev KEY_A, the least likely key on the desk to be bound to
	 * anything, and so an act with no meaning but "somebody is here". */
	uint32_t keycode = 30;
	bool hostile = false;
	if (argc > 2) {
		fprintf(stderr,
			"usage: %s [evdev-keycode | --hostile-keymaps]\n",
			argv[0]);
		return 2;
	}
	if (argc == 2) {
		if (strcmp(argv[1], "--hostile-keymaps") == 0) {
			hostile = true;
		} else {
			keycode = (uint32_t)strtoul(argv[1], NULL, 0);
		}
	}

	struct wl_display *display = wl_display_connect(NULL);
	if (display == NULL) {
		fprintf(stderr, "cannot connect to WAYLAND_DISPLAY\n");
		return 2;
	}

	struct state state = { 0 };
	struct wl_registry *registry = wl_display_get_registry(display);
	wl_registry_add_listener(registry, &registry_listener, &state);
	wl_display_roundtrip(display);

	if (state.seat == NULL || state.manager == NULL) {
		fprintf(stderr, "compositor does not offer wl_seat (%p) and "
			"zwp_virtual_keyboard_manager_v1 (%p)\n",
			(void *)state.seat, (void *)state.manager);
		wl_display_disconnect(display);
		return 2;
	}

	if (hostile) {
		int rc = hostile_keymap_run(display, state.manager, state.seat);
		wl_display_disconnect(display);
		return rc;
	}

	struct zwp_virtual_keyboard_v1 *keyboard =
		zwp_virtual_keyboard_manager_v1_create_virtual_keyboard(
			state.manager, state.seat);

	/* The fd is not read for no_keymap, but the request carries one, so
	 * hand over a real (empty) one rather than a placeholder the
	 * marshaller might refuse. */
	int fd = memfd_create("virtual-keyboard-keymap", MFD_CLOEXEC);
	if (fd < 0) {
		perror("memfd_create");
		wl_display_disconnect(display);
		return 1;
	}
	zwp_virtual_keyboard_v1_keymap(keyboard, KEYMAP_FORMAT_NO_KEYMAP, fd, 0);
	close(fd);

	zwp_virtual_keyboard_v1_key(keyboard, now_ms(), keycode,
		WL_KEYBOARD_KEY_STATE_PRESSED);
	zwp_virtual_keyboard_v1_key(keyboard, now_ms(), keycode,
		WL_KEYBOARD_KEY_STATE_RELEASED);

	if (wl_display_flush(display) < 0) {
		perror("wl_display_flush");
		wl_display_disconnect(display);
		return 1;
	}
	printf("ok   sent a virtual key press and release (%u)\n", keycode);

	/* A roundtrip before going away, so the server has dispatched the key
	 * requests before this client disconnects: destroying the keyboard
	 * and closing the socket straight after the flush leaves whether the
	 * keys landed at all to whichever side reads first. */
	if (wl_display_roundtrip(display) < 0) {
		perror("wl_display_roundtrip");
		wl_display_disconnect(display);
		return 1;
	}

	zwp_virtual_keyboard_v1_destroy(keyboard);
	wl_display_disconnect(display);
	return 0;
}
