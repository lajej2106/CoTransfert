package cotransfert;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Empreintes du dernier parcours du dossier, pour ne pas relire a chaque
 * connexion les fichiers qui n'ont pas bouge (persistance dans
 * .cotransfert/scan-cache.tsv, propre a ce poste, jamais synchronise).
 *
 * Une empreinte n'est reprise que si la taille ET la date de modification sont
 * exactement celles du dernier parcours. Deux precautions la rendent sure :
 *   - un fichier modifie peu avant le parcours (moins de {@link #RACY_MS}) n'est
 *     pas memorise : une ecriture qui tomberait dans la meme granularite de date
 *     que la lecture passerait sinon inapercue ;
 *   - tout le dossier est relu au moins une fois par {@link #FULL_EVERY_MS}, pour
 *     rattraper un outil qui aurait remis l'ancienne date sur un contenu modifie
 *     de meme taille.
 * Le cache n'est qu'une acceleration : absent, illisible ou perime, on relit tout.
 */
final class ScanCache {

    static final long RACY_MS = 3_000;
    static final long FULL_EVERY_MS = 24L * 3600 * 1000;
    private static final String HEADER = "#cotransfert-scan-cache 1\t";

    private record Entry(long size, long mtime, long hash) { }

    private final Path file;
    private final Map<String, Entry> old = new HashMap<>();
    private final Map<String, Entry> fresh = new ConcurrentHashMap<>();
    /** Date de la derniere relecture complete (celle qui a ouvert ce cache). */
    private long fullAt;
    private final long scanStart;
    int reused, read;

    /** Charge le cache pour un parcours qui commence a {@code now}. */
    ScanCache(Path metaDir, long now) {
        this.file = metaDir.resolve("scan-cache.tsv");
        this.scanStart = now;
        this.fullAt = now;
        try (BufferedReader r = Files.newBufferedReader(file, StandardCharsets.UTF_8)) {
            String head = r.readLine();
            if (head == null || !head.startsWith(HEADER)) return;
            long at = Long.parseLong(head.substring(HEADER.length()).trim());
            if (at > now || now - at >= FULL_EVERY_MS) return;     // relecture complete due
            String line;
            while ((line = r.readLine()) != null) {
                String[] f = line.split("\t", 4);
                if (f.length < 4) continue;
                old.put(f[3], new Entry(Long.parseLong(f[0]), Long.parseLong(f[1]), Long.parseLong(f[2])));
            }
            fullAt = at;
        } catch (Exception absentOrBroken) {
            old.clear();
            fullAt = now;
        }
    }

    /** true si ce parcours relit tout le dossier. */
    boolean full() { return old.isEmpty(); }

    /** Empreinte connue pour ce fichier tel qu'il est, ou null s'il faut le relire. */
    Long lookup(String rel, long size, long mtime) {
        Entry e = old.get(rel);
        if (e == null || e.size != size || e.mtime != mtime) return null;
        if (mtime > scanStart - RACY_MS || mtime > System.currentTimeMillis()) return null;
        return e.hash;
    }

    /** Note l'empreinte d'un fichier vu par ce parcours (lue ou reprise). */
    void record(String rel, long size, long mtime, long hash, boolean wasReused) {
        if (wasReused) reused++; else read++;
        if (mtime <= scanStart - RACY_MS) fresh.put(rel, new Entry(size, mtime, hash));
    }

    /** Remplace le cache par ce qu'a vu ce parcours (fichiers disparus ou exclus oublies). */
    void save() {
        Path tmp = file.resolveSibling("scan-cache.tsv.tmp");
        try {
            Files.createDirectories(file.getParent());
            try (BufferedWriter w = Files.newBufferedWriter(tmp, StandardCharsets.UTF_8)) {
                w.write(HEADER + fullAt);
                w.newLine();
                for (Map.Entry<String, Entry> e : fresh.entrySet()) {
                    Entry s = e.getValue();
                    w.write(s.size + "\t" + s.mtime + "\t" + s.hash + "\t" + e.getKey());
                    w.newLine();
                }
            }
            Files.move(tmp, file, StandardCopyOption.REPLACE_EXISTING);
        } catch (Exception e) {
            Agent.log("scan: cache non enregistre (%s), le prochain parcours relira tout", e.getMessage());
            try { Files.deleteIfExists(tmp); } catch (Exception ignore) { }
        }
    }
}
