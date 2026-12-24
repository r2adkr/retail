package dev.retail;

import static dev.retail.Native.t;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.IpPrefix;
import android.net.Uri;
import android.net.VpnService;
import android.os.Build;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.provider.MediaStore;
import android.system.OsConstants;
import android.webkit.MimeTypeMap;
import java.io.IOException;
import java.net.InetAddress;
import java.time.LocalDateTime;
import java.time.format.DateTimeFormatter;
import java.util.Collections;
import java.util.HashSet;
import java.util.Locale;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Runs while the phone is connected: the tunnel, and files other devices send */
public final class RetailService extends VpnService {
    private static final String REQUEST = "request";
    private static final String ACCEPT = "accept";
    private static final String DECLINE = "decline";
    private static final String CONNECTION = "connection";
    private static final String FILES = "files";
    private static final String OWN_FILES = "own_files_servers";
    private static final int RUNNING = 1;

    private static RetailService current;
    /** The last request's error, for the screen */
    static volatile String error;
    /** A request is under way */
    static volatile boolean busy;
    /**
     * Offers accepted so far, asked about or not. They stay: no number comes twice, and a second
     * press may come when the file is saved already.
     */
    static final Set<Long> TAKEN = ConcurrentHashMap.newKeySet();
    /** Held while Android names a file: of two with one name at once it may keep only one */
    private static final Object NAMING = new Object();

    private final Handler main = new Handler(Looper.getMainLooper());
    private int lastStart;

    static synchronized RetailService current() {
        return current;
    }

    private static synchronized void setCurrent(RetailService s) {
        current = s;
    }

    /** `request` goes to the engine once the service can open a tunnel */
    static void start(Context c, JSONObject request) {
        error = null;
        busy = true;
        c.startForegroundService(
                new Intent(c, RetailService.class).putExtra(REQUEST, request.toString()));
    }

    static boolean wasOn(Context c) {
        return c.getSharedPreferences("retail", 0).getBoolean("on", false);
    }

    /**
     * Files from the administrator's own devices are saved without asking. Chosen for each server:
     * in someone else's network those are not the user's.
     */
    static boolean takesOwnFiles(Context c, String server) {
        return c.getSharedPreferences("retail", 0)
                .getStringSet(OWN_FILES, Collections.emptySet())
                .contains(server);
    }

    static void takeOwnFiles(Context c, String server, boolean on) {
        SharedPreferences p = c.getSharedPreferences("retail", 0);
        // A copy: the set Android hands out must not be changed
        Set<String> servers = new HashSet<>(p.getStringSet(OWN_FILES, Collections.emptySet()));
        if (on) {
            servers.add(server);
        } else {
            servers.remove(server);
        }
        p.edit().putStringSet(OWN_FILES, servers).apply();
        if (on) {
            // One may be waiting already
            Native.BACKGROUND.execute(RetailService::answerOffers);
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        Native.init(this);
        NotificationManager m = getSystemService(NotificationManager.class);
        m.createNotificationChannel(
                new NotificationChannel(
                        CONNECTION, t("Connection"), NotificationManager.IMPORTANCE_LOW));
        m.createNotificationChannel(
                new NotificationChannel(
                        FILES,
                        t("Files from other devices"),
                        NotificationManager.IMPORTANCE_HIGH));
        setCurrent(this);
        watchFiles();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        lastStart = startId;
        startForeground(RUNNING, running());
        String action = intent == null ? null : intent.getAction();
        if (ACCEPT.equals(action) || DECLINE.equals(action)) {
            long id = intent.getLongExtra("id", 0);
            String name = intent.getStringExtra("name");
            getSystemService(NotificationManager.class).cancel(FILES, (int) id);
            if (ACCEPT.equals(action)) {
                accept(id, name);
            } else {
                decline(id);
            }
            return START_STICKY;
        }
        String request = intent == null ? null : intent.getStringExtra(REQUEST);
        Native.BACKGROUND.execute(() -> connect(request));
        return START_STICKY;
    }

    private void connect(String request) {
        String failed = null;
        try {
            if (request != null) {
                failed = Native.request(new JSONObject(request));
            } else if (!Native.status().optBoolean("running")) {
                // The system started this: an always-on VPN, or the app again
                // after memory ran out
                failed = Native.request(Native.op("connect"));
            }
        } catch (JSONException e) {
            failed = e.toString();
        }
        android.util.Log.i("retail", "connecting: " + (failed == null ? "done" : failed));
        error = failed;
        busy = false;
        settle();
    }

    /** Remembers whether the phone is connected, and ends when it is not */
    void settle() {
        boolean on = Native.status().optBoolean("running");
        getSharedPreferences("retail", 0).edit().putBoolean("on", on).apply();
        main.post(
                () -> {
                    if (!on && !busy) {
                        stopForeground(STOP_FOREGROUND_REMOVE);
                        stopSelf(lastStart);
                    }
                });
    }

    /** Another VPN app took over, or the user turned this one off in Settings */
    @Override
    public void onRevoke() {
        Native.BACKGROUND.execute(
                () -> {
                    Native.request(Native.op("disconnect"));
                    settle();
                });
    }

    @Override
    public void onDestroy() {
        setCurrent(null);
        super.onDestroy();
    }

    /** From the engine: the tunnel's descriptor. Replaces the one before. */
    int open(JSONObject wanted) throws Exception {
        Builder b =
                new Builder()
                        .setSession("retail")
                        .setMtu(wanted.getInt("mtu"))
                        .setMetered(false)
                        .setConfigureIntent(screen())
                        .addAddress(wanted.getString("ip"), 32);
        route(b, wanted.getString("mesh"));
        JSONArray routes = wanted.getJSONArray("routes");
        for (int i = 0; i < routes.length(); i++) {
            route(b, routes.getString(i));
        }
        if (wanted.getBoolean("exit")) {
            // IPv6 is not allowed, so Android blocks it instead of letting it
            // go around the exit node
            route(b, "0.0.0.0/0");
            if (Build.VERSION.SDK_INT >= 33) {
                // The local network stays reachable, as on computers
                for (String local :
                        new String[] {"10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"}) {
                    b.excludeRoute(prefix(local));
                }
            }
        } else {
            // Everything else goes on as without a VPN
            b.allowFamily(OsConstants.AF_INET);
            b.allowFamily(OsConstants.AF_INET6);
        }
        ParcelFileDescriptor fd = b.establish();
        return fd == null ? -1 : fd.detachFd();
    }

    private static void route(Builder b, String net) {
        int slash = net.indexOf('/');
        b.addRoute(net.substring(0, slash), Integer.parseInt(net.substring(slash + 1)));
    }

    private static IpPrefix prefix(String net) throws Exception {
        int slash = net.indexOf('/');
        // An address, so nothing is looked up
        return new IpPrefix(
                InetAddress.getByName(net.substring(0, slash)),
                Integer.parseInt(net.substring(slash + 1)));
    }

    private PendingIntent screen() {
        return PendingIntent.getActivity(
                this, 0, new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE);
    }

    private Notification running() {
        return new Notification.Builder(this, CONNECTION)
                .setSmallIcon(R.drawable.notification)
                .setColor(getColor(R.color.blue))
                .setContentTitle("retail")
                .setContentText(t("Connection"))
                .setContentIntent(screen())
                .setOngoing(true)
                .setShowWhen(false)
                .build();
    }

    // Files

    private static boolean watching;

    /** One thread for good: each offer wakes one waiting thread only */
    private static synchronized void watchFiles() {
        if (watching) {
            return;
        }
        watching = true;
        Thread t =
                new Thread(
                        () -> {
                            while (true) {
                                Native.waitForFile();
                                answerOffers();
                            }
                        },
                        "files");
        t.setDaemon(true);
        t.start();
    }

    /** Takes the listed offers that need no question, and asks about the others */
    private static void answerOffers() {
        // One pass at a time, or one would ask about what the other takes
        synchronized (TAKEN) {
            JSONObject state = Native.status();
            JSONArray offers = state.optJSONArray("offers");
            RetailService s = current();
            if (s == null || offers == null) {
                return;
            }
            boolean own = takesOwnFiles(s, state.optString("server"));
            for (int i = 0; i < offers.length(); i++) {
                JSONObject o = offers.optJSONObject(i);
                long id = o.optLong("id");
                if (own && o.optBoolean("own")) {
                    s.take(id, o.optString("name"), true);
                } else if (!TAKEN.contains(id)) {
                    s.offer(o);
                }
            }
        }
    }

    private Notification.Action action(String what, String label, JSONObject offer) {
        long id = offer.optLong("id");
        Intent i =
                new Intent(this, RetailService.class)
                        .setAction(what)
                        // Tells one offer's intents from another's
                        .setData(Uri.parse("retail:" + what + "/" + id))
                        .putExtra("id", id)
                        .putExtra("name", offer.optString("name"));
        PendingIntent p =
                PendingIntent.getForegroundService(this, 0, i, PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Action.Builder(null, label, p).build();
    }

    private void offer(JSONObject o) {
        String text = o.optString("text");
        Notification n =
                new Notification.Builder(this, FILES)
                        .setSmallIcon(R.drawable.notification)
                        .setColor(getColor(R.color.blue))
                        .setContentTitle(o.optString("title"))
                        .setContentText(text)
                        .setStyle(new Notification.BigTextStyle().bigText(text))
                        .setContentIntent(screen())
                        .setAutoCancel(true)
                        // The sender waits no longer
                        .setTimeoutAfter(120_000)
                        .setOnlyAlertOnce(true)
                        .addAction(action(ACCEPT, t("Accept"), o))
                        .addAction(action(DECLINE, t("Decline"), o))
                        .build();
        getSystemService(NotificationManager.class).notify(FILES, (int) o.optLong("id"), n);
    }

    void decline(long id) {
        getSystemService(NotificationManager.class).cancel(FILES, (int) id);
        Native.BACKGROUND.execute(
                () -> {
                    try {
                        Native.request(Native.op("decline").put("id", id));
                    } catch (JSONException e) {
                        throw new IllegalArgumentException(e);
                    }
                    settle();
                });
    }

    void accept(long id, String name) {
        take(id, name, false);
    }

    private void take(long id, String name, boolean unasked) {
        boolean first = TAKEN.add(id);
        if (first) {
            getSystemService(NotificationManager.class).cancel(FILES, (int) id);
        }
        Native.BACKGROUND.execute(
                () -> {
                    if (first) {
                        save(id, name, unasked);
                    }
                    // Also after a second press, which may have started the service
                    settle();
                });
    }

    /** `name` with the time in it, for when there are too many files of that name */
    private static String dated(String name) {
        int dot = name.lastIndexOf('.');
        int end = dot > 0 ? dot : name.length();
        DateTimeFormatter f = DateTimeFormatter.ofPattern("yyyy-MM-dd HH-mm-ss", Locale.ROOT);
        return name.substring(0, end) + " " + LocalDateTime.now().format(f) + name.substring(end);
    }

    /** A new file in Downloads, which only this app sees until `publish` */
    private static Uri create(ContentResolver r, String name) throws IOException {
        ContentValues v = new ContentValues();
        v.put(MediaStore.Downloads.DISPLAY_NAME, name);
        v.put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS);
        v.put(MediaStore.Downloads.IS_PENDING, 1);
        int dot = name.lastIndexOf('.');
        String type =
                MimeTypeMap.getSingleton()
                        .getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
        v.put(MediaStore.Downloads.MIME_TYPE, type == null ? "application/octet-stream" : type);
        Uri file;
        try {
            file = r.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
        } catch (RuntimeException e) {
            // Android 10 counts the files of one name here, later ones in `publish`
            android.util.Log.w("retail", "a new file", e);
            v.put(MediaStore.Downloads.DISPLAY_NAME, dated(name));
            file = r.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
        }
        if (file == null) {
            throw new IOException("Android made no file");
        }
        return file;
    }

    private static void publish(ContentResolver r, Uri file, String name) throws IOException {
        ContentValues v = new ContentValues();
        v.put(MediaStore.Downloads.IS_PENDING, 0);
        try {
            if (r.update(file, v, null, null) > 0) {
                return;
            }
        } catch (RuntimeException e) {
            // Android numbers 32 files of one name and refuses the next
            android.util.Log.w("retail", "showing a file", e);
        }
        v.put(MediaStore.Downloads.DISPLAY_NAME, dated(name));
        if (r.update(file, v, null, null) < 1) {
            throw new IOException("Android did not show the file");
        }
    }

    /** Into Downloads, where it appears once it is whole */
    private void save(long id, String name, boolean unasked) {
        ContentResolver r = getContentResolver();
        Uri to = null;
        JSONObject result = new JSONObject();
        try {
            ParcelFileDescriptor fd;
            synchronized (NAMING) {
                to = create(r, name);
                // Only now it is on the disk, where Android looks for names in use
                fd = r.openFileDescriptor(to, "w");
            }
            if (fd == null) {
                throw new IOException("Android did not open the file");
            }
            result = Native.receiveFile(id, fd.detachFd(), unasked);
            if (!result.has("text")) {
                throw new IOException(result.optString("error"));
            }
            if (!result.optBoolean("failed")) {
                synchronized (NAMING) {
                    publish(r, to, name);
                }
            }
        } catch (IOException | RuntimeException e) {
            android.util.Log.e("retail", "saving a file", e);
            String why = e.getMessage() == null ? e.toString() : e.getMessage();
            result = Native.fileNotSaved(id, result.optLong("transfer"), name, why);
        }
        boolean saved = result.has("text") && !result.optBoolean("failed");
        if (!saved && to != null) {
            try {
                r.delete(to, null, null);
            } catch (RuntimeException e) {
                android.util.Log.w("retail", "removing what was not saved", e);
            }
        }
        String text = result.optString("text");
        Notification.Builder n =
                new Notification.Builder(this, FILES)
                        .setSmallIcon(R.drawable.notification)
                        .setColor(getColor(R.color.blue))
                        .setContentTitle(name)
                        .setContentText(text)
                        .setStyle(new Notification.BigTextStyle().bigText(text))
                        .setOnlyAlertOnce(true)
                        .setAutoCancel(true);
        if (saved) {
            Intent open =
                    new Intent(Intent.ACTION_VIEW)
                            .setDataAndType(to, r.getType(to))
                            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
            n.setContentIntent(
                    PendingIntent.getActivity(this, (int) id, open, PendingIntent.FLAG_IMMUTABLE));
        }
        getSystemService(NotificationManager.class).notify(FILES, (int) id, n.build());
    }
}
