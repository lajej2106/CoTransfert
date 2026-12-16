package cotransfert;

/** Lance le faux serveur Drime des tests Java, seul, pour les essais de bout en bout du hub Rust. */
public final class FakeDrimeMain {
    public static void main(String[] args) throws Exception {
        FakeDrimeServer s = new FakeDrimeServer(args.length > 0 ? args[0] : "jeton-essai");
        System.out.println(s.apiUrl());
        System.out.flush();
        Thread.sleep(Long.MAX_VALUE);
    }
}
