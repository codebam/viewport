/* SPDX-License-Identifier: MIT
 *
 * GTK4 + WebKitGTK 6.0 wrapper for artery_shell_gtk.
 *
 * Compiled with GTK4 and WebKitGTK 6.0 headers present: drives a real
 * GtkApplicationWindow + WebKitWebView with UserContentManager "viewport"
 * handler, SUBFRAME_GUARD user script, transparent CSS when
 * VIEWPORT_SHELL_TRANSPARENT is set, Showing { Shell, Fallback, ErrorPage }
 * recovery, and exit codes 87 (RETRY_WITHOUT_DMABUF) / 88 (DEGRADED_EXHAUSTED).
 *
 * Without GTK4/WebKitGTK headers: compiles cleanly as a stub returning -1
 * (ENOSYS) so pure-Blood state machine tests run without GUI dependencies.
 */
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define ARTERY_GTK_APP_ID "dev.viewport.shell"
#define ARTERY_GTK_FALLBACK_URI "file:///fallback.html"
#define ARTERY_GTK_EXIT_RETRY_WITHOUT_DMABUF 87
#define ARTERY_GTK_EXIT_DEGRADED_EXHAUSTED 88

#define ARTERY_GTK_CRASH_LIMIT 3
#define ARTERY_GTK_DEGRADED_RELOAD_LIMIT 5

#if __has_include(<gtk/gtk.h>) && __has_include(<webkit/webkit.h>)
#define ARTERY_HAS_WEBKITGTK 1
#endif

int artery_gtk_available(void)
{
#ifdef ARTERY_HAS_WEBKITGTK
    return 1;
#else
    return 0;
#endif
}

typedef void (*ArteryGtkMessageCb)(void *user, const char *json);
typedef int (*ArteryGtkOriginAllowedCb)(void *user, const char *uri);

#ifdef ARTERY_HAS_WEBKITGTK

#include <gtk/gtk.h>
#include <webkit/webkit.h>

typedef enum {
    ARTERY_SHOWING_SHELL = 0,
    ARTERY_SHOWING_FALLBACK = 1,
    ARTERY_SHOWING_ERROR_PAGE = 2,
} ArteryShowing;

typedef struct {
    const char *shell_url;
    const char *subframe_guard_js;
    const char *fallback_html;
    int transparent;
    int inspector;
    int degraded;
    int exit_code;
    int has_exit_code;
    ArteryShowing showing;
    uint32_t crashes;
    uint32_t died;
    uint32_t slow_reloads;
    gint64 last_death_us;
    guint pending_reload_id;
    int origin_allowed;
    int has_uri;
    GtkApplication *app;
    WebKitWebView *view;
    void *user;
    ArteryGtkMessageCb on_message;
    ArteryGtkOriginAllowedCb check_origin;
} ArteryGtkShell;

static void cancel_pending_reload(ArteryGtkShell *s)
{
    if (s->pending_reload_id != 0) {
        g_source_remove(s->pending_reload_id);
        s->pending_reload_id = 0;
    }
}

static void apply_shell_reload(ArteryGtkShell *s, int bypass_cache)
{
    if (s->showing == ARTERY_SHOWING_FALLBACK) {
        webkit_web_view_load_html(s->view,
            s->fallback_html != NULL ? s->fallback_html : "",
            ARTERY_GTK_FALLBACK_URI);
        return;
    }
    if (s->showing == ARTERY_SHOWING_SHELL && s->origin_allowed) {
        if (bypass_cache) {
            webkit_web_view_reload_bypass_cache(s->view);
        } else {
            webkit_web_view_reload(s->view);
        }
        return;
    }
    s->showing = ARTERY_SHOWING_SHELL;
    webkit_web_view_load_uri(s->view, s->shell_url);
}

static gboolean on_pending_reload_timer(gpointer data)
{
    ArteryGtkShell *s = (ArteryGtkShell *)data;
    s->pending_reload_id = 0;
    apply_shell_reload(s, 0);
    return G_SOURCE_REMOVE;
}

static void on_uri_notify(GObject *obj, GParamSpec *pspec, gpointer user_data)
{
    (void)pspec;
    ArteryGtkShell *s = (ArteryGtkShell *)user_data;
    const char *uri = webkit_web_view_get_uri(WEBKIT_WEB_VIEW(obj));
    if (uri == NULL) {
        s->has_uri = 0;
        s->origin_allowed = 0;
        return;
    }
    s->has_uri = 1;
    if (s->check_origin != NULL) {
        s->origin_allowed = s->check_origin(s->user, uri) ? 1 : 0;
    } else {
        s->origin_allowed = (strncmp(uri, "file://", 7) == 0 ||
                             strncmp(uri, "http://127.0.0.1", 16) == 0 ||
                             strncmp(uri, "http://localhost", 16) == 0) ? 1 : 0;
    }
}

static void on_script_message(WebKitUserContentManager *mgr, JSCValue *val, gpointer user_data)
{
    (void)mgr;
    ArteryGtkShell *s = (ArteryGtkShell *)user_data;
    if (!s->origin_allowed || s->on_message == NULL || val == NULL) {
        return;
    }
    char *json = jsc_value_is_string(val)
        ? jsc_value_to_string(val)
        : jsc_value_to_json(val, 0);
    if (json != NULL) {
        s->on_message(s->user, json);
        g_free(json);
    }
}

static gboolean on_load_failed(WebKitWebView *view, WebKitLoadEvent evt,
    const char *failing_uri, GError *error, gpointer user_data)
{
    (void)evt;
    ArteryGtkShell *s = (ArteryGtkShell *)user_data;
    if (error != NULL && g_error_matches(error, WEBKIT_NETWORK_ERROR, WEBKIT_NETWORK_ERROR_CANCELLED)) {
        return TRUE;
    }
    if (s->showing == ARTERY_SHOWING_FALLBACK ||
        (failing_uri != NULL && strcmp(failing_uri, ARTERY_GTK_FALLBACK_URI) == 0)) {
        s->showing = ARTERY_SHOWING_ERROR_PAGE;
        return FALSE;
    }
    s->showing = ARTERY_SHOWING_FALLBACK;
    webkit_web_view_load_html(view,
        s->fallback_html != NULL ? s->fallback_html : "",
        ARTERY_GTK_FALLBACK_URI);
    return TRUE;
}

static void on_web_process_terminated(WebKitWebView *view,
    WebKitWebProcessTerminationReason reason, gpointer user_data)
{
    (void)view;
    ArteryGtkShell *s = (ArteryGtkShell *)user_data;
    if (reason == WEBKIT_WEB_PROCESS_TERMINATED_BY_API) {
        return;
    }
    gint64 now = g_get_monotonic_time();
    if (s->last_death_us > 0 && (now - s->last_death_us) >= 60 * G_USEC_PER_SEC) {
        s->crashes = 0;
        s->died = 0;
        s->slow_reloads = 0;
    }
    s->last_death_us = now;
    s->died++;

    if (reason == WEBKIT_WEB_PROCESS_EXCEEDED_MEMORY_LIMIT) {
        s->slow_reloads++;
        if (s->slow_reloads > ARTERY_GTK_DEGRADED_RELOAD_LIMIT) {
            s->exit_code = ARTERY_GTK_EXIT_DEGRADED_EXHAUSTED;
            s->has_exit_code = 1;
            g_application_quit(G_APPLICATION(s->app));
            return;
        }
        guint delay = 1u << (s->slow_reloads - 1u);
        if (delay > 30u) {
            delay = 30u;
        }
        cancel_pending_reload(s);
        s->pending_reload_id = g_timeout_add_seconds(delay, on_pending_reload_timer, s);
        return;
    }

    s->crashes++;
    if (s->crashes < ARTERY_GTK_CRASH_LIMIT) {
        cancel_pending_reload(s);
        apply_shell_reload(s, 0);
        return;
    }
    if (!s->degraded) {
        s->exit_code = ARTERY_GTK_EXIT_RETRY_WITHOUT_DMABUF;
        s->has_exit_code = 1;
        g_application_quit(G_APPLICATION(s->app));
        return;
    }
    s->slow_reloads++;
    if (s->slow_reloads > ARTERY_GTK_DEGRADED_RELOAD_LIMIT) {
        s->exit_code = ARTERY_GTK_EXIT_DEGRADED_EXHAUSTED;
        s->has_exit_code = 1;
        g_application_quit(G_APPLICATION(s->app));
        return;
    }
    guint delay = 1u << (s->slow_reloads - 1u);
    if (delay > 30u) {
        delay = 30u;
    }
    cancel_pending_reload(s);
    s->pending_reload_id = g_timeout_add_seconds(delay, on_pending_reload_timer, s);
}

static void on_activate(GtkApplication *app, gpointer user_data)
{
    ArteryGtkShell *s = (ArteryGtkShell *)user_data;
    s->app = app;

    WebKitUserContentManager *mgr = webkit_user_content_manager_new();
    webkit_user_content_manager_register_script_message_handler(mgr, "viewport", NULL);
    if (s->subframe_guard_js != NULL && s->subframe_guard_js[0] != '\0') {
        WebKitUserScript *guard = webkit_user_script_new(
            s->subframe_guard_js,
            WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES,
            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
            NULL,
            NULL);
        if (guard != NULL) {
            webkit_user_content_manager_add_script(mgr, guard);
            webkit_user_script_unref(guard);
        }
    }

    WebKitWebView *view = WEBKIT_WEB_VIEW(g_object_new(
        WEBKIT_TYPE_WEB_VIEW,
        "user-content-manager", mgr,
        NULL));
    s->view = view;

    GdkRGBA bg = s->transparent
        ? (GdkRGBA){0.0, 0.0, 0.0, 0.0}
        : (GdkRGBA){0.0, 0.0, 0.0, 1.0};
    webkit_web_view_set_background_color(view, &bg);

    if (s->inspector) {
        WebKitSettings *settings = webkit_web_view_get_settings(view);
        if (settings != NULL) {
            webkit_settings_set_enable_developer_extras(settings, TRUE);
        }
    }

    g_signal_connect(mgr, "script-message-received::viewport", G_CALLBACK(on_script_message), s);
    g_signal_connect(view, "notify::uri", G_CALLBACK(on_uri_notify), s);
    g_signal_connect(view, "load-failed", G_CALLBACK(on_load_failed), s);
    g_signal_connect(view, "web-process-terminated", G_CALLBACK(on_web_process_terminated), s);

    GtkWidget *window = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(window), "viewport shell");
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
    gtk_window_set_child(GTK_WINDOW(window), GTK_WIDGET(view));

    if (s->transparent) {
        GtkCssProvider *css = gtk_css_provider_new();
        gtk_css_provider_load_from_data(css,
            "window, window > * { background: transparent; }", -1);
        gtk_style_context_add_provider_for_display(
            gtk_widget_get_display(window),
            GTK_STYLE_PROVIDER(css),
            GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
        g_object_unref(css);
    }

    webkit_web_view_load_uri(view, s->shell_url);
    gtk_window_present(GTK_WINDOW(window));
    g_object_unref(mgr);
}

int artery_gtk_run(
    const char *shell_url,
    const char *subframe_guard_js,
    const char *fallback_html,
    int transparent,
    int inspector,
    int degraded,
    void *user,
    ArteryGtkMessageCb on_message,
    ArteryGtkOriginAllowedCb check_origin)
{
    if (shell_url == NULL || shell_url[0] == '\0') {
        return 1;
    }
    ArteryGtkShell shell;
    memset(&shell, 0, sizeof(shell));
    shell.shell_url = shell_url;
    shell.subframe_guard_js = subframe_guard_js;
    shell.fallback_html = fallback_html;
    shell.transparent = transparent;
    shell.inspector = inspector;
    shell.degraded = degraded;
    shell.showing = ARTERY_SHOWING_SHELL;
    shell.user = user;
    shell.on_message = on_message;
    shell.check_origin = check_origin;

    GtkApplication *app = gtk_application_new(ARTERY_GTK_APP_ID, G_APPLICATION_NON_UNIQUE);
    g_signal_connect(app, "activate", G_CALLBACK(on_activate), &shell);
    int status = g_application_run(G_APPLICATION(app), 0, NULL);
    cancel_pending_reload(&shell);
    g_object_unref(app);

    if (shell.has_exit_code) {
        return shell.exit_code;
    }
    return status;
}

#else /* !ARTERY_HAS_WEBKITGTK */

int artery_gtk_run(
    const char *shell_url,
    const char *subframe_guard_js,
    const char *fallback_html,
    int transparent,
    int inspector,
    int degraded,
    void *user,
    ArteryGtkMessageCb on_message,
    ArteryGtkOriginAllowedCb check_origin)
{
    (void)shell_url;
    (void)subframe_guard_js;
    (void)fallback_html;
    (void)transparent;
    (void)inspector;
    (void)degraded;
    (void)user;
    (void)on_message;
    (void)check_origin;
    return -ENOSYS;
}

#endif /* ARTERY_HAS_WEBKITGTK */
