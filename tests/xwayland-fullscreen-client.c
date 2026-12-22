// SPDX-License-Identifier: MIT
// A window shaped like FINAL FANTASY XVI: an X11 client whose WM_CLASS is the
// game's Steam app id, _NET_WM_WINDOW_TYPE_NORMAL, and a fullscreen request in
// whatever shape the caller names.
//
//   xwayland-fullscreen-client pre   _NET_WM_STATE=FULLSCREEN before the map
//   xwayland-fullscreen-client post  mapped windowed, then a ClientMessage
//   xwayland-fullscreen-client prop  mapped windowed, then the property is
//                                    written directly after three seconds —
//                                    the shape Wine uses, and the game's
//   xwayland-fullscreen-client maximize-prop
//                                    mapped windowed, then
//                                    _NET_WM_STATE_MAXIMIZED_VERT/HORZ
//                                    written directly after three seconds,
//                                    and cleared after five
//   xwayland-fullscreen-client maximize-client
//                                    mapped windowed, then maximize
//                                    ClientMessage ADD after three seconds,
//                                    and TOGGLE after five
//   xwayland-fullscreen-client minimize-client
//                                    mapped and focused, then WM_CHANGE_STATE
//                                    IconicState after two seconds and
//                                    NormalState after four, then waits for
//                                    the X input focus to come back (`refocused`)
//   xwayland-fullscreen-client minimize-prop
//                                    mapped and focused, then
//                                    _NET_WM_STATE_HIDDEN written directly
//                                    after two seconds and cleared after four,
//                                    then waits for the focus back (`refocused`)
//   xwayland-fullscreen-client plain no request at all (control)
//
// Prints `mapped 0xID` once up and painted, and one line per request it makes
// (`wrote property`, `cleared property`, `sent maximize add`,
// `sent maximize toggle`); after that it serves events until killed.
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

// Monotonic seconds. `time(NULL)` is quantized to whole seconds, so "three
// seconds after the map" was really anywhere from two to three — and the
// test's wait has to be wider than the write it waits for.
static double now_seconds(void) {
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

// The EWMH _NET_WM_STATE ClientMessage: action is 0 remove, 1 add, 2 toggle.
static void send_net_wm_state(Display *d, Window root, Window win,
		Atom net_state, long action, Atom first, Atom second)
{
	XEvent e;
	memset(&e, 0, sizeof(e));
	e.xclient.type = ClientMessage;
	e.xclient.window = win;
	e.xclient.message_type = net_state;
	e.xclient.format = 32;
	e.xclient.data.l[0] = action;
	e.xclient.data.l[1] = (long)first;
	e.xclient.data.l[2] = (long)second;
	e.xclient.data.l[3] = 1; // normal application
	e.xclient.data.l[4] = 0;
	XSendEvent(d, root, False,
		SubstructureRedirectMask | SubstructureNotifyMask, &e);
	XFlush(d);
}

int main(int argc, char **argv) {
	const char *mode = argc > 1 ? argv[1] : "prop";

	Display *d = XOpenDisplay(NULL);
	if (!d) {
		fprintf(stderr, "no X display — is Xwayland running?\n");
		return 2;
	}
	int screen = DefaultScreen(d);
	Window root = RootWindow(d, screen);
	Window win = XCreateSimpleWindow(d, root, 0, 0, 512, 288, 0,
		BlackPixel(d, screen), WhitePixel(d, screen));

	XStoreName(d, win, "FINAL FANTASY XVI");
	XClassHint class_hint = { .res_name = "ffxvi.exe",
		.res_class = "steam_app_2515020" };
	XSetClassHint(d, win, &class_hint);
	XSelectInput(d, win, StructureNotifyMask | ExposureMask);

	Atom net_type = XInternAtom(d, "_NET_WM_WINDOW_TYPE", False);
	Atom net_normal = XInternAtom(d, "_NET_WM_WINDOW_TYPE_NORMAL", False);
	XChangeProperty(d, win, net_type, XA_ATOM, 32, PropModeReplace,
		(unsigned char *)&net_normal, 1);

	Atom net_state = XInternAtom(d, "_NET_WM_STATE", False);
	Atom fullscreen = XInternAtom(d, "_NET_WM_STATE_FULLSCREEN", False);
	Atom maximize_vert = XInternAtom(d, "_NET_WM_STATE_MAXIMIZED_VERT", False);
	Atom maximize_horz = XInternAtom(d, "_NET_WM_STATE_MAXIMIZED_HORZ", False);
	Atom hidden = XInternAtom(d, "_NET_WM_STATE_HIDDEN", False);
	Atom wm_change_state = XInternAtom(d, "WM_CHANGE_STATE", False);

	if (strcmp(mode, "pre") == 0) {
		// The state is on the window before it is mapped, which is what
		// a manager reads at MapRequest time.
		XChangeProperty(d, win, net_state, XA_ATOM, 32, PropModeReplace,
			(unsigned char *)&fullscreen, 1);
	}

	XMapWindow(d, win);
	XFlush(d);

	int stage = 0;
	int painted = 0;
	int restored_reported = 0;
	double mapped_at = 0;
	const int minimize_mode = strcmp(mode, "minimize-client") == 0
		|| strcmp(mode, "minimize-prop") == 0;
	for (;;) {
		XEvent event;
		while (XPending(d)) {
			XNextEvent(d, &event);
			if (event.type == MapNotify) {
				GC gc = XCreateGC(d, win, 0, NULL);
				XSetForeground(d, gc, WhitePixel(d, screen));
				XFillRectangle(d, win, gc, 0, 0, 512, 288);
				XFreeGC(d, gc);
				XFlush(d);
				printf("mapped 0x%lx\n", (unsigned long)win);
				fflush(stdout);
				painted = 1;
				mapped_at = now_seconds();

				if (strcmp(mode, "post") == 0 && stage == 0) {
					stage = 1;
					// A runtime request, the way a client asks
					// a manager directly.
					send_net_wm_state(d, root, win, net_state, 1,
						fullscreen, 0);
				}
			}
		}
		if (painted && minimize_mode) {
			if (stage == 0 && now_seconds() - mapped_at >= 2.0) {
				// Only once the compositor has focused the window: the
				// restore is meant to put the focus back, so the test needs
				// to know it had it first.
				Window focus;
				int revert;
				XGetInputFocus(d, &focus, &revert);
				if (focus == win) {
					if (strcmp(mode, "minimize-client") == 0) {
						XEvent e;
						memset(&e, 0, sizeof(e));
						e.xclient.type = ClientMessage;
						e.xclient.window = win;
						e.xclient.message_type = wm_change_state;
						e.xclient.format = 32;
						e.xclient.data.l[0] = 3; // IconicState
						XSendEvent(d, root, False,
							SubstructureRedirectMask | SubstructureNotifyMask, &e);
						XFlush(d);
						printf("sent minimize\n");
						fflush(stdout);
					} else {
						Atom atoms[1] = { hidden };
						XChangeProperty(d, win, net_state, XA_ATOM, 32,
							PropModeReplace, (unsigned char *)atoms, 1);
						XFlush(d);
						printf("wrote hidden\n");
						fflush(stdout);
					}
					stage = 1;
				}
			} else if (stage == 1 && now_seconds() - mapped_at >= 4.0) {
				if (strcmp(mode, "minimize-client") == 0) {
					XEvent e;
					memset(&e, 0, sizeof(e));
					e.xclient.type = ClientMessage;
					e.xclient.window = win;
					e.xclient.message_type = wm_change_state;
					e.xclient.format = 32;
					e.xclient.data.l[0] = 1; // NormalState
					XSendEvent(d, root, False,
						SubstructureRedirectMask | SubstructureNotifyMask, &e);
					XFlush(d);
					printf("sent restore\n");
					fflush(stdout);
				} else {
					XChangeProperty(d, win, net_state, XA_ATOM, 32,
						PropModeReplace, NULL, 0);
					XFlush(d);
					printf("cleared hidden\n");
					fflush(stdout);
				}
				stage = 2;
			} else if (stage == 2 && !restored_reported) {
				Window focus;
				int revert;
				XGetInputFocus(d, &focus, &revert);
				if (focus == win) {
					printf("refocused\n");
					fflush(stdout);
					restored_reported = 1;
				}
			}
		} else if (painted && stage == 0
			&& now_seconds() - mapped_at >= 3.0) {
			if (strcmp(mode, "prop") == 0) {
				// The shape Wine actually uses: the new state is
				// written straight into the property, well after the
				// window mapped — no ClientMessage follows, and
				// nothing else announces the change.
				XChangeProperty(d, win, net_state, XA_ATOM, 32,
					PropModeReplace,
					(unsigned char *)&fullscreen, 1);
				XFlush(d);
				printf("wrote property\n");
				fflush(stdout);
				stage = 1;
			} else if (strcmp(mode, "maximize-prop") == 0) {
				// The same direct write for the two halves of
				// _NET_WM_STATE_MAXIMIZED; the client sets both
				// itself and nothing else announces the change.
				Atom atoms[2] = { maximize_vert, maximize_horz };
				XChangeProperty(d, win, net_state, XA_ATOM, 32,
					PropModeReplace,
					(unsigned char *)atoms, 2);
				XFlush(d);
				printf("wrote property\n");
				fflush(stdout);
				stage = 1;
			} else if (strcmp(mode, "maximize-client") == 0) {
				// The EWMH request shape: ADD both maximize axes.
				send_net_wm_state(d, root, win, net_state, 1,
					maximize_vert, maximize_horz);
				printf("sent maximize add\n");
				fflush(stdout);
				stage = 1;
			}
		} else if (painted && stage == 1
			&& now_seconds() - mapped_at >= 5.0) {
			if (strcmp(mode, "maximize-prop") == 0) {
				// Removing the state is a property write with no
				// maximized atoms left in it.
				Atom atoms[2] = { maximize_vert, maximize_horz };
				XChangeProperty(d, win, net_state, XA_ATOM, 32,
					PropModeReplace,
					(unsigned char *)atoms, 0);
				XFlush(d);
				printf("cleared property\n");
				fflush(stdout);
				stage = 2;
			} else if (strcmp(mode, "maximize-client") == 0) {
				// EWMH action 2 (TOGGLE) takes maximized back off.
				send_net_wm_state(d, root, win, net_state, 2,
					maximize_vert, maximize_horz);
				printf("sent maximize toggle\n");
				fflush(stdout);
				stage = 2;
			}
		}
		usleep(50000);
	}
	return 0;
}
