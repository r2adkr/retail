package dev.retail;

import android.content.Context;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONException;
import org.json.JSONObject;

/** The engine: src/app.rs, in this process. Text crosses as UTF-8 JSON. */
final class Native {
    static {
        System.loadLibrary("retail");
    }

    /** For calls, which may take seconds */
    static final ExecutorService BACKGROUND = Executors.newCachedThreadPool();

    private static JSONObject labels = new JSONObject();

    private Native() {}

    private static native byte[] start(byte[] dir, byte[] language);

    private static native byte[] labels();

    private static native byte[] state();

    private static native byte[] call(byte[] request);

    private static native byte[] send(byte[] request, int fd, long size);

    private static native byte[] receive(long id, int fd, boolean unasked);

    private static native byte[] notSaved(long id, long transfer, byte[] name, byte[] error);

    static native void waitForFile();

    private static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.UTF_8);
    }

    private static JSONObject json(byte[] b) {
        try {
            return new JSONObject(new String(b, StandardCharsets.UTF_8));
        } catch (JSONException | NullPointerException e) {
            android.util.Log.e("retail", "an answer of the engine", e);
            return new JSONObject();
        }
    }

    /** Starts the engine once; what was wrong, or null */
    static synchronized String init(Context c) {
        // Again each time: the phone's language may have changed
        File dir = new File(c.getNoBackupFilesDir(), "retail");
        JSONObject r =
                json(start(bytes(dir.getPath()), bytes(Locale.getDefault().toLanguageTag())));
        labels = json(labels());
        return r.optString("error", null);
    }

    /** A fixed text in the phone's language; view.rs lists them */
    static String t(String english) {
        return labels.optString(english, english);
    }

    static JSONObject status() {
        return json(state());
    }

    /** What went wrong, or null */
    static String request(JSONObject request) {
        return json(call(bytes(request.toString()))).optString("error", null);
    }

    static JSONObject op(String op, String... more) {
        JSONObject o = new JSONObject();
        try {
            o.put("op", op);
            for (int i = 0; i + 1 < more.length; i += 2) {
                o.put(more[i], more[i + 1]);
            }
        } catch (JSONException e) {
            throw new IllegalArgumentException(e);
        }
        return o;
    }

    static JSONObject sendFile(String ip, String device, String name, int fd, long size) {
        return json(send(bytes(op("send", "ip", ip, "device", device, "name", name).toString()), fd, size));
    }

    static JSONObject receiveFile(long id, int fd, boolean unasked) {
        return json(receive(id, fd, unasked));
    }

    /** For a file Android did not store: declines it if it is still offered */
    static JSONObject fileNotSaved(long id, long transfer, String name, String error) {
        return json(notSaved(id, transfer, bytes(name), bytes(error)));
    }

    // Called by the engine

    /** A tunnel as wanted; its descriptor, or -1 when Android refuses */
    static int open(byte[] wanted) {
        RetailService s = RetailService.current();
        if (s == null) {
            return -1;
        }
        try {
            return s.open(new JSONObject(new String(wanted, StandardCharsets.UTF_8)));
        } catch (Exception e) {
            android.util.Log.e("retail", "opening the tunnel", e);
            return -1;
        }
    }

    /** Keeps the engine's own sockets out of the tunnel it carries */
    static boolean protect(int socket) {
        RetailService s = RetailService.current();
        return s == null || s.protect(socket);
    }
}
