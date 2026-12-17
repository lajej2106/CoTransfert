package cotransfert;

import java.awt.Point;
import java.awt.Rectangle;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.function.BooleanSupplier;

/**
 * Deux vrais controleurs clavier-souris Java, cote client, relies par le hub Rust.
 * Tout ce qui touche au poste est une doublure : ni Robot, ni fenetre, ni vrai
 * presse-papiers. Arguments : port, secret, "actif" ou "inactif" (relais du hub).
 */
public final class KmRelayMain {

    private static int fails;

    /** Un poste client : son controleur, et ce qu'il a rejoue. */
    private static final class Poste implements Km.Env, KmInject.Sink, KmCapture.Grabber, Km.Clip {
        final Km km = new Km(this);
        final List<String> log = new CopyOnWriteArrayList<>();
        volatile KmCapture.Listener capture;
        volatile Point pointer = new Point(900, 500);
        volatile String text;
        volatile Thread loop;

        Poste(KmSettings.Edge edge) {
            km.configure(new KmSettings(true, edge, 0, KmSettings.Hotkey.parse("Ctrl+Alt+F12"), 0, true), false, "direct", true);
        }

        void connect(int port, Crypto.Key key) {
            loop = new Thread(() -> km.clientLoop(() -> "127.0.0.1", port, key));
            loop.setDaemon(true);
            loop.start();
        }

        /** Pousse le pointeur contre un bord, apres l'en avoir eloigne. */
        void push(int x) {
            pointer = new Point(900, 500);
            km.tick();
            pointer = new Point(x, 500);
            km.tick();
            km.tick();
        }

        // Env
        @Override public boolean headless() { return false; }
        @Override public KmInject.Sink sink() { return this; }
        @Override public KmCapture.Grabber grabber() { return this; }
        @Override public Point pointer() { return pointer; }
        @Override public Rectangle[] screens() { return new Rectangle[] { new Rectangle(0, 0, 1920, 1080) }; }
        @Override public long nowMs() { return System.nanoTime() / 1_000_000; }
        @Override public Km.Clip clip() { return this; }
        // Presse-papiers
        @Override public String read() { return text; }
        @Override public void write(String t) { text = t; }
        // Capture
        @Override public void start(KmSettings s, KmCapture.Listener l) { capture = l; }
        @Override public void stop(Point p) { }
        // Injection
        @Override public void enter(KmSettings.Edge edge, int pos) { log.add("enter " + edge); }
        @Override public void move(int dx, int dy) { log.add("move " + dx + " " + dy); }
        @Override public void button(int b, boolean down) { log.add("button " + b + " " + down); }
        @Override public void wheel(int n) { log.add("wheel " + n); }
        @Override public void key(int vk, int loc, boolean down) { log.add("key " + vk + " " + down); }
        @Override public void releaseAll() { log.add("releaseAll"); }
        @Override public int ignored() { return 0; }
    }

    public static void main(String[] args) throws Exception {
        int port = Integer.parseInt(args[0]);
        Crypto.Key key = Crypto.derive(args[1]);
        Poste a = new Poste(KmSettings.Edge.RIGHT), b = new Poste(KmSettings.Edge.LEFT);
        a.connect(port, key);
        b.connect(port, key);

        if (args[2].equals("inactif")) {
            await("liens gardes ouverts", () -> linked(a) && linked(b));
            Thread.sleep(3000);
            check("relais inactif : lien stable, prise refusee", linked(a) && !a.km.ready() && !a.km.toggle().ok());
            System.exit(fails == 0 ? 0 : 1);
        }

        await("les deux clients se voient a travers le hub", () -> a.km.ready() && b.km.ready());

        a.text = "copie de A é€ ".repeat(5000);
        a.push(1919);
        check("bord d'ecran : A pilote", a.km.state() == Km.State.DRIVING);
        await("B est pilote, entree par le bord oppose", () -> b.km.state() == Km.State.DRIVEN && b.log.contains("enter LEFT"));
        a.capture.event(KmProtocol.key(65, 1, true));
        a.capture.event(KmProtocol.button(1, true));
        a.capture.event(KmProtocol.wheel(-2));
        for (int i = 0; i < 1000; i++) a.capture.event(KmProtocol.move(1, -1));
        await("touche, bouton et molette rejoues", () -> b.log.containsAll(List.of("key 65 true", "button 1 true", "wheel -2")));
        await("1000 deplacements : somme exacte", () -> sum(b, 1) == 1000 && sum(b, 2) == -1000);
        await("texte copie de A recu par B (150 Ko)", () -> a.text.equals(b.text));

        a.capture.event(KmProtocol.button(1, false));
        await("bouton relache", () -> b.log.contains("button 1 false"));
        b.text = "copie de B";
        b.push(0);
        await("retour par le bord de B : chacun chez soi", () -> a.km.state() == Km.State.IDLE && b.km.state() == Km.State.IDLE);
        await("texte copie de B revenu chez A", () -> "copie de B".equals(a.text));

        Thread.sleep(Km.TOGGLE_GUARD_MS + 100);
        check("bascule : B pilote A", b.km.toggle().ok());
        await("A est pilote", () -> a.km.state() == Km.State.DRIVEN);
        b.km.toggle();
        await("B rend la main", () -> a.km.state() == Km.State.IDLE);

        boolean one = true;
        for (int i = 0; i < 5; i++) {
            Thread.sleep(Km.TOGGLE_GUARD_MS + 100);
            Thread t = new Thread(a.km::toggle);
            t.start();
            b.km.toggle();
            t.join();
            Thread.sleep(300);
            one &= (a.km.state() == Km.State.DRIVING && b.km.state() == Km.State.DRIVEN)
                    || (b.km.state() == Km.State.DRIVING && a.km.state() == Km.State.DRIVEN);
            (a.km.state() == Km.State.DRIVING ? a : b).km.toggle();
            Thread.sleep(300);
            one &= a.km.state() == Km.State.IDLE && b.km.state() == Km.State.IDLE;
        }
        check("prises croisees (5 fois) : toujours un seul pilote", one);

        Thread.sleep(Km.TOGGLE_GUARD_MS + 100);
        a.km.toggle();
        await("A pilote de nouveau", () -> b.km.state() == Km.State.DRIVEN);
        b.log.clear();
        // A disparait : son controleur est reconfigure (plus de reconnexion) et son lien coupe
        a.km.configure(KmSettings.DEFAULT, false, "direct", true);
        java.lang.reflect.Field f = Km.class.getDeclaredField("link");
        f.setAccessible(true);
        ((KmLink) f.get(a.km)).close("essai");
        await("A disparait : B est libere, tout est relache", () -> b.km.state() == Km.State.IDLE && b.log.contains("releaseAll"));
        await("B sait qu'il est seul, son lien tient", () -> !b.km.ready() && linked(b));

        Poste c = new Poste(KmSettings.Edge.RIGHT);
        c.connect(port, key);
        await("un autre client prend la place de A", () -> c.km.ready() && b.km.ready());
        System.exit(fails == 0 ? 0 : 1);
    }

    private static boolean linked(Poste p) { return p.km.json().contains("\"linked\":true"); }

    private static int sum(Poste p, int axis) {
        return p.log.stream().filter(s -> s.startsWith("move ")).mapToInt(s -> Integer.parseInt(s.split(" ")[axis])).sum();
    }

    private static void await(String what, BooleanSupplier ok) throws InterruptedException {
        long end = System.nanoTime() + 10_000_000_000L;
        while (!ok.getAsBoolean() && System.nanoTime() < end) Thread.sleep(5);
        check(what, ok.getAsBoolean());
    }

    private static void check(String what, boolean ok) {
        System.out.println((ok ? "  OK   " : "  ECHEC ") + what);
        if (!ok) fails++;
    }
}
