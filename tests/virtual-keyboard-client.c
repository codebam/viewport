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

int main(int argc, char *argv[])
{
	/* evdev KEY_A, the least likely key on the desk to be bound to
	 * anything, and so an act with no meaning but "somebody is here". */
	uint32_t keycode = 30;
	if (argc > 2) {
		fprintf(stderr, "usage: %s [evdev-keycode]\n", argv[0]);
		return 2;
	}
	if (argc == 2) {
		keycode = (uint32_t)strtoul(argv[1], NULL, 0);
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
