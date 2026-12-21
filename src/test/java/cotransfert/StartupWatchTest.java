package cotransfert;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.Callable;

/**
 * Modifications faites sur un poste PENDANT son demarrage, une fois le dossier
 * parcouru et avant l'envoi du manifeste : elles doivent arriver sur l'autre poste
 * dans la meme session, sans conflit.
 */
public final class StartupWatchTest {

    public static void main(String[] args) throws Exception {
        if (args.length < 1) { System.err.println("usage: StartupWatchTest <dossier-de-travail>"); System.exit(2); }
        Path work = Path.of(args[0]).toAbsolutePath().resolve("startup-" + System.nanoTime());
        Path a = Files.createDirectories(work.resolve("A")), b = Files.createDirectories(work.resolve("B"));
        for (String f : new String[] { "modifie.txt", "supprime.txt", "revenu.txt", "intact.txt" }) {
            Files.writeString(a.resolve(f), "v1 " + f);
        }

        // 1re session : les deux index connaissent les fichiers.
        run(a, b, null, () -> Files.exists(b.resolve("intact.txt")) && Files.exists(b.resolve("modifie.txt"))
                && Files.exists(b.resolve("supprime.txt")) && Files.exists(b.resolve("revenu.txt")));

        // 2e session : A est modifie juste avant que son manifeste (deja calcule) parte.
        run(a, b, () -> {
            Files.writeString(a.resolve("modifie.txt"), "v2");
            Files.writeString(a.resolve("nouveau.txt"), "neuf");
            Files.delete(a.resolve("supprime.txt"));
            Files.delete(a.resolve("revenu.txt"));
            Thread.sleep(600);                                  // la suppression est signalee...
            Files.writeString(a.resolve("revenu.txt"), "v2");   // ... puis le fichier revient
            Thread.sleep(600);
            return true;
        }, () -> "v2".equals(read(b.resolve("modifie.txt"))) && "neuf".equals(read(b.resolve("nouveau.txt")))
                && !Files.exists(b.resolve("supprime.txt")) && "v2".equals(read(b.resolve("revenu.txt"))));

        for (Path side : new Path[] { a, b }) {
            try (var files = Files.list(side)) {
                if (files.anyMatch(p -> p.getFileName().toString().contains(".conflict-peer-"))) fail("faux conflit dans " + side);
            }
        }
        System.out.println("STARTUP WATCH TEST: OK");
        System.exit(0);
    }

    /** Une session entre A et B, jusqu'a ce que done soit vrai. beforeManifest : execute dans l'envoi du manifeste de A. */
    private static void run(Path a, Path b, Callable<Boolean> beforeManifest, Callable<Boolean> done) throws Exception {
        Socket ca, cb;
        try (ServerSocket srv = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            ca = new Socket(srv.getInetAddress(), srv.getLocalPort());
            cb = srv.accept();
        }
        Transfer.Session sa = new Transfer.TcpSession(ca), sb = new Transfer.TcpSession(cb);
        Transfer.Session hooked = new Transfer.Session() {
            @Override public void sendFile(Transfer.Msg m, InputStream src) throws IOException {
                if (beforeManifest != null && m.relPath.endsWith("MANIFEST")) {
                    try { beforeManifest.call(); } catch (Exception e) { throw new IOException(e); }
                }
                sa.sendFile(m, src);
            }
            @Override public Transfer.Msg recvHeader() throws IOException { return sa.recvHeader(); }
            @Override public void copyContentTo(Transfer.Msg m, OutputStream dst) throws IOException { sa.copyContentTo(m, dst); }
            @Override public void close() { sa.close(); }
        };
        Thread ta = new Thread(() -> new SyncEngine(a, true, SyncEngine.ConflictPolicy.KEEP_BOTH).run(hooked, "hub[s]", "sa"));
        Thread tb = new Thread(() -> new SyncEngine(b, false, SyncEngine.ConflictPolicy.KEEP_BOTH).run(sb, "client[s]", "sb"));
        ta.start(); tb.start();
        long end = System.currentTimeMillis() + 20_000;
        while (!done.call()) {
            if (System.currentTimeMillis() > end) fail("une modification faite pendant le demarrage n'est pas arrivee");
            Thread.sleep(100);
        }
        Thread.sleep(500);
        sa.close(); sb.close();
        ta.join(10_000); tb.join(10_000);
    }

    private static String read(Path p) throws IOException { return Files.exists(p) ? Files.readString(p) : null; }

    private static void fail(String why) {
        System.out.println("STARTUP WATCH TEST: ECHEC - " + why);
        System.exit(1);
    }
}
