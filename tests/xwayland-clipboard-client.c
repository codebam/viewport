// SPDX-License-Identifier: MIT
//
// The X11 half of the clipboard bridge.
//
// Three things an X11 application does with CLIPBOARD, because the bridge has
// two directions and each one is answered by a different process:
//
//   (no mode)      paste — ask the X server for CLIPBOARD and read the answer.
//   --copy TEXT    copy — own CLIPBOARD and answer for TEXT until killed.
//   --owner        who owns CLIPBOARD: "owned" or "none".
//
// Pasting is what a toolkit does when somebody presses Ctrl+V: ask the server
// for CLIPBOARD in the type a toolkit pastes text as, and read what comes back.
// Under Xwayland the answer is not the server's to give — the compositor has
// to have told Xwayland that it holds the selection and what types it offers —
// so this is the client half of a question a Wayland client cannot ask.
//
// Copying is the other direction: the X client owns the X11 selection, and the
// compositor is the only thing that can translate that into an offer Wayland
// clients can paste from. Nothing else does it on Xwayland's behalf, so a copy
// made here is pasted in a Wayland client only if the bridge re-advertised it.
//
// Asking who owns the selection is how the retraction is checked: when the
// compositor forgets the text it was offering, the X11 clipboard must have no
// owner at all — an owner that answers with nothing is an empty offer that
// looks like a real one, and a paste into an X11 application reads a bogus
// empty clipboard instead of finding no selection and falling back.
//
// The text arrives on stdout. Exit 0 when it did, 1 when a paste was refused
// or came back empty, 2 when the test could not run at all.

#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

// How long to wait for the events this needs. Everything here is answered by
// the compositor and Xwayland, which are on the same machine; a deadline is
// for the failure case, not for a slow one.
#define MAP_TIMEOUT 10
#define FOCUS_TIMEOUT 10
#define SELECTION_TIMEOUT 5

// How long `--copy` keeps the selection. The test kills the client when it is
// done with it; this is only so a client somebody left behind does not hold
// the clipboard for the rest of the session.
#define COPY_LIFETIME 120

static Atom intern(Display *display, const char *name) {
	return XInternAtom(display, name, False);
}

static int wait_for(Display *display, int type, XEvent *event, int seconds) {
	time_t deadline = time(NULL) + seconds;
	while (time(NULL) < deadline) {
		while (XPending(display)) {
			XNextEvent(display, event);
			if (event->type == type) {
				return 1;
			}
		}
		usleep(20000);
	}
	return 0;
}

// A window to be a view in, mapped and made the input focus where the mode
// needs it.
//
// The paste mode needs the focus: the compositor only lets an X client read a
// selection the X side does not own while an X window holds the keyboard, and
// a client that never got it would be measuring that rule instead of the one
// this is here for. The copy mode needs the map so that the window is an
// ordinary mapped view — the point of it is to be the thing a user copied
// from — but not the focus.
static int make_window(Display *display, const char *title, int want_focus) {
	int screen = DefaultScreen(display);
	Window window = XCreateSimpleWindow(display, RootWindow(display, screen), 0, 0, 400, 300, 0,
	                                    BlackPixel(display, screen), WhitePixel(display, screen));
	XStoreName(display, window, title);
	XSelectInput(display, window, StructureNotifyMask | FocusChangeMask);
	XMapWindow(display, window);
	XFlush(display);

	XEvent event;
	if (!wait_for(display, MapNotify, &event, MAP_TIMEOUT)) {
		fprintf(stderr, "the window was never mapped\n");
		return None;
	}
	if (!want_focus) {
		return window;
	}

	// Focus is set by the compositor a moment after the map, and how long
	// that takes is not something to hard-code.
	Window focused = None;
	int revert = 0;
	time_t deadline = time(NULL) + FOCUS_TIMEOUT;
	while (time(NULL) < deadline) {
		XGetInputFocus(display, &focused, &revert);
		if (focused == window) {
			return window;
		}
		usleep(100000);
	}
	fprintf(stderr, "the window never held the input focus\n");
	return None;
}

// Paste CLIPBOARD as text, and write it to stdout.
static int paste(Display *display) {
	Window window = make_window(display, "viewport-clipboard-test", 1);
	if (window == None) {
		return 2;
	}

	Atom clipboard = intern(display, "CLIPBOARD");
	Atom utf8 = intern(display, "UTF8_STRING");
	Atom property = intern(display, "VIEWPORT_CLIPBOARD_TEST");

	// A paste under load can come back empty once: the selection owner is
	// another process, and the bridge answers from whatever it holds at that
	// instant. A toolkit pastes again; a single-shot request measures the
	// transient instead of the bridge, which is how this test read an empty
	// clipboard on a busy CI runner while the Wayland side held the text.
	// Retry the whole request, and treat an empty answer as a failure to
	// retry — never as a successful empty paste, which is what exit 0 with
	// zero bytes used to be.
	unsigned char *data = NULL;
	unsigned long items = 0;
	const char *why = "the selection request was never answered";
	XEvent event;
	for (int attempt = 0; attempt < 5; attempt++) {
		if (attempt > 0) {
			usleep(200000);
		}
		// A late notify from the previous attempt would answer this one
		// before its data lands; anything pending now is stale by definition.
		while (XPending(display)) {
			XNextEvent(display, &event);
		}
		XDeleteProperty(display, window, property);
		XConvertSelection(display, clipboard, utf8, property, window, CurrentTime);
		XFlush(display);

		if (!wait_for(display, SelectionNotify, &event, SELECTION_TIMEOUT)) {
			why = "the selection request was never answered";
			continue;
		}
		if (event.xselection.property == None) {
			why = "the selection request was refused";
			continue;
		}

		Atom type;
		int format;
		unsigned long remaining;
		if (data != NULL) {
			XFree(data);
			data = NULL;
		}
		items = 0;
		if (XGetWindowProperty(display, window, property, 0, 65536, False, AnyPropertyType, &type,
		                       &format, &items, &remaining, &data) != Success ||
		    data == NULL) {
			why = "the selection property was empty";
			continue;
		}
		if (items == 0) {
			why = "the selection property was empty";
			continue;
		}
		break;
	}
	if (data == NULL || items == 0) {
		fprintf(stderr, "%s (after retries)\n", why);
		return 1;
	}

	fwrite(data, 1, items, stdout);
	XFree(data);
	return 0;
}

// Own CLIPBOARD, offer TEXT, and answer for it until killed.
//
// This is what an X11 application does when somebody presses Ctrl+C, and the
// selection lives exactly as long as this process does: there is no buffer
// behind an X selection either, only an owner that answers requests.
static int copy(Display *display, const char *text) {
	Window window = make_window(display, "viewport-clipboard-copy-test", 0);
	if (window == None) {
		return 2;
	}

	Atom clipboard = intern(display, "CLIPBOARD");
	Atom targets = intern(display, "TARGETS");
	Atom utf8 = intern(display, "UTF8_STRING");
	Atom plain = intern(display, "text/plain");
	Atom plain_utf8 = intern(display, "text/plain;charset=utf-8");
	Atom string_type = intern(display, "STRING");

	XSetSelectionOwner(display, clipboard, window, CurrentTime);
	XFlush(display);
	if (XGetSelectionOwner(display, clipboard) != window) {
		fprintf(stderr, "the X server would not give us the selection\n");
		return 1;
	}
	// The test waits for this rather than for a sleep: the selection exists
	// from here on, and not a moment before. The window id goes with it so
	// that a later owner query can tell this client's claim from the
	// compositor's.
	printf("owning 0x%lx\n", window);
	fflush(stdout);

	time_t deadline = time(NULL) + COPY_LIFETIME;
	XEvent event;
	while (time(NULL) < deadline) {
		while (XPending(display)) {
			XNextEvent(display, &event);
			if (event.type == SelectionClear) {
				// Somebody else took the clipboard. Nothing left to answer
				// for; this is not a failure of the client.
				fprintf(stderr, "the selection was taken away\n");
				return 0;
			}
			if (event.type != SelectionRequest) {
				continue;
			}
			XSelectionRequestEvent *request = &event.xselectionrequest;
			XSelectionEvent notify;
			memset(&notify, 0, sizeof notify);
			notify.type = SelectionNotify;
			notify.display = request->display;
			notify.requestor = request->requestor;
			notify.selection = request->selection;
			notify.target = request->target;
			notify.time = request->time;
			notify.property = None;

			// ICCCM: a requestor that names no property means the target
			// atom itself. Every toolkit negotiates a property, but the
			// obsolete form costs one line to answer.
			Atom property = request->property == None ? request->target : request->property;

			if (request->target == targets) {
				Atom offered[] = {targets, utf8, plain_utf8, plain, string_type};
				XChangeProperty(display, request->requestor, property, XA_ATOM, 32,
				                PropModeReplace, (unsigned char *)offered,
				                (int)(sizeof offered / sizeof offered[0]));
				notify.property = property;
			} else if (request->target == utf8 || request->target == plain_utf8 ||
			           request->target == plain || request->target == string_type) {
				XChangeProperty(display, request->requestor, property, request->target, 8,
				                PropModeReplace, (const unsigned char *)text,
				                (int)strlen(text));
				notify.property = property;
			}
			// Any other target is answered with property None, which is the
			// only way to refuse a conversion.
			XSendEvent(display, request->requestor, False, 0, (XEvent *)&notify);
			XFlush(display);
		}
		usleep(20000);
	}
	return 0;
}

// Who owns CLIPBOARD: "none", or the owner's window id in hex.
//
// The id rather than a yes/no: the compositor holds the X11 selection on its
// own Xwayland window while it is offering something, and a client holds it
// while the X side is what was copied. A test that only asked whether anybody
// owns it could not tell the bridge's claim from the application's.
static int owner(Display *display) {
	Atom clipboard = intern(display, "CLIPBOARD");
	Window holder = XGetSelectionOwner(display, clipboard);
	if (holder == None) {
		printf("none\n");
	} else {
		printf("0x%lx\n", holder);
	}
	return 0;
}

int main(int argc, char **argv) {
	Display *display = XOpenDisplay(NULL);
	if (!display) {
		fprintf(stderr, "no display — is Xwayland running?\n");
		return 2;
	}

	int status;
	if (argc > 2 && strcmp(argv[1], "--copy") == 0) {
		status = copy(display, argv[2]);
	} else if (argc > 1 && strcmp(argv[1], "--owner") == 0) {
		status = owner(display);
	} else if (argc > 1) {
		fprintf(stderr, "usage: %s [--copy TEXT | --owner]\n", argv[0]);
		status = 2;
	} else {
		status = paste(display);
	}
	XCloseDisplay(display);
	return status;
}
