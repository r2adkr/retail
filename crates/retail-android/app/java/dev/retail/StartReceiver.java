package dev.retail;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.net.VpnService;

/** After a restart or an update of the app: connected again if it was before */
public final class StartReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent intent) {
        if (RetailService.wasOn(c) && VpnService.prepare(c) == null) {
            RetailService.start(c, Native.op("resume"));
        }
    }
}
