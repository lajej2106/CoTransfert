package cotransfert;

import java.io.FileOutputStream;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.Arrays;

/**
 * Fichier tenu ouvert par une autre application sur le poste qui recoit (cas
 * d'un journal applicatif synchronise : l'application garde son .log ouvert, et
 * Windows refuse alors de le remplacer). Le moteur ne doit pas s'arreter : les
 * autres fichiers continuent d'arriver, et la version en attente est posee des
 * que le fichier est libere.
 *
 * Second cas : un journal qui grossit pendant qu'on l'envoie. L'empreinte
 * annoncee doit etre celle des octets reellement envoyes, sinon le pair garde
 * une reference fausse et voit ensuite des conflits qui n'existent pas.
 *
 * Simple main, code de sortie non nul en cas d'echec :
 *   java -cp "build/classes;build/test-classes" cotransfert.LockedFileTest <dossier-de-travail>
 */
public final class LockedFileTest {

    public static void main(String[] args) throws Exception {
        if (args.length < 1) { System.err.println("usage: LockedFileTest <dossier-de-travail>"); System.exit(2); }
        Path work = Path.of(args[0]).toAbsolutePath().resolve("locked-file");
        Path a = Files.createDirectories(work.resolve("A-" + System.nanoTime()));
        Path b = Files.createDirectories(work.resolve("B-" + System.nanoTime()));
        Path logA = a.resolve("logs/app.log"), logB = b.resolve("logs/app.log");
        // Le journal nait sur A seulement : il est reellement transfere vers B par la
        // premiere synchro, donc les deux index le connaissent ensuite (contrairement
        // a un fichier deja identique des deux cotes, que personne ne pousse).
        Files.createDirectories(logA.getParent());
        Files.writeString(logA, "ligne 1\n");

        Socket[] pair = connectedPair();
        Transfer.TcpSession sa = new Transfer.TcpSession(pair[0]);
        Transfer.TcpSession sb = new Transfer.TcpSession(pair[1]);
        Thread ta = new Thread(() -> new SyncEngine(a, true, SyncEngine.ConflictPolicy.KEEP_BOTH).run(sa, "hub[v]", "va"), "moteur-A");
        Thread tb = new Thread(() -> new SyncEngine(b, false, SyncEngine.ConflictPolicy.KEEP_BOTH).run(sb, "client[v]", "vb"), "moteur-B");
        ta.setDaemon(true); tb.setDaemon(true);
        ta.start(); tb.start();

        // Session etablie : on attend que le journal v1 soit arrive A->B a l'identique
        // (contenu, pas seulement presence) pour que les deux index le connaissent
        // AVANT de commencer le scenario du fichier verrouille.
        byte[] v1 = Files.readAllBytes(logA);
        await("le journal v1 n'arrive pas sur B a l'identique (session non etablie)", 30_000,
                () -> Files.exists(logB) && Arrays.equals(Files.readAllBytes(logB), v1));
        Thread.sleep(2000);   // laisse les deux index se stabiliser sur v1

        // --- 1. fichier tenu ouvert sur B, nouvelle version envoyee par A ---
        byte[] v2 = "ligne 1\nligne 2\n".getBytes(StandardCharsets.UTF_8);
        try (FileOutputStream holder = new FileOutputStream(logB.toFile(), true)) {   // java.io : sans partage de suppression
            Files.write(logA, v2);
            Thread.sleep(3000);                                    // le cadre arrive sur B, qui ne peut pas le poser
            Files.writeString(a.resolve("apres.txt"), "apres");
            await("B ne recoit plus rien apres un fichier verrouille (moteur arrete ?)", 20_000,
                    () -> Files.exists(b.resolve("apres.txt")));
            if (!tb.isAlive()) fail("le moteur de B s'est arrete sur un fichier verrouille");
        }
        // Fichier libere : la version en attente doit etre posee toute seule.
        await("la version en attente n'est jamais posee une fois le fichier libere", 60_000,
                () -> Arrays.equals(Files.readAllBytes(logB), v2));

        // --- 2. journal qui grossit pendant les envois ---
        Path growA = a.resolve("logs/grossit.log"), growB = b.resolve("logs/grossit.log");
        Thread writer = new Thread(() -> {
            byte[] line = ("x".repeat(200) + "\n").getBytes(StandardCharsets.UTF_8);
            try (var out = Files.newOutputStream(growA, StandardOpenOption.CREATE, StandardOpenOption.APPEND)) {
                for (int i = 0; i < 4000; i++) {
                    out.write(line);
                    if (i % 20 == 0) { out.flush(); Thread.sleep(5); }
                }
            } catch (Exception e) { throw new RuntimeException(e); }
        }, "ecrivain");
        writer.start();
        writer.join();
        await("le journal qui grossissait ne converge pas", 60_000,
                () -> Files.exists(growB) && Files.size(growB) == Files.size(growA)
                        && Index.hashFile(growB) == Index.hashFile(growA));
        Thread.sleep(2500);
        try (var s = Files.walk(b)) {
            if (s.anyMatch(p -> p.getFileName().toString().contains(Conflicts.COPY_TAG)))
                fail("un faux conflit a ete cree sur B pour un journal qui ne faisait que grossir");
        }
        try (var s = Files.walk(a)) {
            if (s.anyMatch(p -> p.getFileName().toString().contains(Conflicts.COPY_TAG)))
                fail("un faux conflit a ete cree sur A pour un journal qui ne faisait que grossir");
        }
        if (!ta.isAlive() || !tb.isAlive()) fail("un moteur s'est arrete pendant l'envoi d'un journal qui grossit");

        sa.close(); sb.close();
        ta.join(15_000); tb.join(15_000);
        System.out.println("OK: fichier verrouille differe puis pose, journal qui grossit sans faux conflit");
        System.exit(0);
    }

    private interface Check { boolean ok() throws IOException; }

    private static void await(String what, long ms, Check c) throws Exception {
        long deadline = System.currentTimeMillis() + ms;
        while (System.currentTimeMillis() < deadline) {
            try { if (c.ok()) return; } catch (IOException e) { /* en cours d'ecriture */ }
            Thread.sleep(200);
        }
        fail(what);
    }

    private static void fail(String what) {
        System.err.println("ECHEC: " + what);
        System.exit(1);
    }

    private static Socket[] connectedPair() throws IOException {
        try (ServerSocket srv = new ServerSocket()) {
            srv.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            Socket c = new Socket();
            c.connect(new InetSocketAddress(InetAddress.getLoopbackAddress(), srv.getLocalPort()), 3000);
            return new Socket[] { srv.accept(), c };
        }
    }
}
