package cotransfert;

import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.FileTime;

/**
 * Cache des empreintes du parcours : un fichier inchange n'est pas relu, tout
 * changement de taille ou de date le fait relire, un fichier tout juste ecrit
 * n'est jamais repris du cache, et tout est relu une fois par jour.
 */
public final class ScanCacheTest {

    private static final long HOUR = 3600_000L;

    public static void main(String[] args) throws Exception {
        if (args.length < 1) { System.err.println("usage: ScanCacheTest <dossier-de-travail>"); System.exit(2); }
        Path meta = Files.createDirectories(Path.of(args[0]).toAbsolutePath()
                .resolve("scancache-" + System.nanoTime()).resolve(".cotransfert"));
        long now = System.currentTimeMillis();
        long old = now - HOUR;

        // 1er parcours : rien en cache, tout est lu.
        ScanCache c = new ScanCache(meta, now);
        check(c.full(), "premier parcours : relecture complete attendue");
        check(c.lookup("a.txt", 10, old) == null, "premier parcours : aucune empreinte connue");
        c.record("a.txt", 10, old, 111, false);
        c.record("b.txt", 20, old, 222, false);
        c.record("recent.txt", 30, now - 500, 333, false);     // ecrit juste avant le parcours
        c.record("tab\there.txt", 40, old, 444, false);        // nom avec tabulation
        c.save();

        // 2e parcours, 10 min plus tard.
        long t2 = now + 10 * 60_000;
        c = new ScanCache(meta, t2);
        check(!c.full(), "deuxieme parcours : le cache doit servir");
        check(Long.valueOf(111).equals(c.lookup("a.txt", 10, old)), "fichier inchange : empreinte reprise");
        check(Long.valueOf(444).equals(c.lookup("tab\there.txt", 40, old)), "nom avec tabulation : empreinte reprise");
        check(c.lookup("b.txt", 21, old) == null, "taille changee : le fichier doit etre relu");
        check(c.lookup("b.txt", 20, old + 1) == null, "date changee : le fichier doit etre relu");
        check(c.lookup("recent.txt", 30, now - 500) == null, "fichier recent au parcours precedent : jamais memorise");
        check(c.lookup("inconnu.txt", 1, old) == null, "fichier nouveau : relu");
        // Fichier modifie pendant ce parcours, avec l'ancienne date remise juste avant : relu.
        c.record("a.txt", 10, old, 111, true);
        c.record("b.txt", 20, t2 - 100, 999, false);           // recent : pas memorise
        c.save();                                              // tab\there.txt non revu : oublie

        c = new ScanCache(meta, t2 + 60_000);
        check(Long.valueOf(111).equals(c.lookup("a.txt", 10, old)), "empreinte reprise toujours memorisee");
        check(c.lookup("b.txt", 20, t2 - 100) == null, "fichier recent au parcours precedent : relu");
        check(c.lookup("tab\there.txt", 40, old) == null, "fichier non revu : oublie");

        // Plus de 24 h apres la derniere relecture complete : on relit tout.
        c = new ScanCache(meta, now + ScanCache.FULL_EVERY_MS + 1);
        check(c.full() && c.lookup("a.txt", 10, old) == null, "relecture complete quotidienne attendue");

        // Horloge revenue en arriere : on ne fait pas confiance au cache.
        c = new ScanCache(meta, now - HOUR);
        check(c.full(), "cache venu du futur : relecture complete attendue");

        // Cache abime : on relit tout, sans erreur.
        Files.writeString(meta.resolve("scan-cache.tsv"), "#cotransfert-scan-cache 1\tpas-un-nombre\n1\t2\t3\ta\n");
        check(new ScanCache(meta, now).full(), "cache illisible : relecture complete attendue");

        // Sur un vrai fichier : sa vraie date, puis une reecriture de meme taille.
        Path f = meta.resolveSibling("vrai.txt");
        Files.writeString(f, "AAAA");
        Files.setLastModifiedTime(f, FileTime.fromMillis(old));
        long m1 = Files.getLastModifiedTime(f).toMillis();
        c = new ScanCache(meta, now);
        c.record("vrai.txt", Files.size(f), m1, Index.hashFile(f), false);
        c.save();
        Files.writeString(f, "BBBB");                           // meme taille, nouvelle date
        long m2 = Files.getLastModifiedTime(f).toMillis();
        c = new ScanCache(meta, now + 60_000);
        check(m2 != m1 && c.lookup("vrai.txt", Files.size(f), m2) == null, "reecriture de meme taille : relue");

        System.out.println("SCAN CACHE TEST: OK");
        System.exit(0);
    }

    private static void check(boolean ok, String what) {
        if (!ok) { System.err.println("ECHEC : " + what); System.exit(1); }
    }
}
