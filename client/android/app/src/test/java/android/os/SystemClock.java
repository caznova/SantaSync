package android.os;

/**
 * JVM unit tests only: a controllable replacement for the mockable SDK stub, which always
 * returns 0 under {@code unitTests.isReturnDefaultValues}. Test classes precede the mockable
 * android.jar on the unit-test classpath, so unmodified production code reads this clock.
 * Every value defaults to the stub's 0 and {@link #reset()} restores it after each test.
 */
public final class SystemClock {
    private static volatile long elapsed = 0L;

    SystemClock() {}

    public static void set(long elapsedMillis) { elapsed = elapsedMillis; }

    public static void reset() { elapsed = 0L; }

    public static long elapsedRealtime() { return elapsed; }

    public static long elapsedRealtimeNanos() { return elapsed * 1_000_000L; }

    public static long uptimeMillis() { return elapsed; }

    public static long uptimeNanos() { return elapsed * 1_000_000L; }

    public static long currentThreadTimeMillis() { return 0L; }

    public static boolean setCurrentTimeMillis(long millis) { return false; }

    public static void sleep(long ms) {}

    public static java.time.Clock currentGnssTimeClock() { return null; }

    public static java.time.Clock currentNetworkTimeClock() { return null; }
}
