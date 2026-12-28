package dev.oxide.plugin.share;

import java.io.Closeable;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.SecureRandom;
import java.util.zip.DataFormatException;
import java.util.zip.Deflater;
import java.util.zip.Inflater;
import javax.crypto.Cipher;
import javax.crypto.Mac;
import javax.crypto.spec.GCMParameterSpec;
import javax.crypto.spec.SecretKeySpec;

/**
 * One connection between a server and a helper. Every message is compressed, encrypted and
 * authenticated with AES-GCM, under keys made from the shared key and a random number from each
 * side, so a recorded connection cannot be replayed and a peer without the key gets nowhere.
 *
 * <p>Compression runs on from message to message: neighbouring chunks have much in common.
 *
 * <p>One thread may send while another receives; {@link #send} is not for several threads at once.
 */
final class Link implements Closeable {

    private static final byte[] MAGIC = "OXSHARE1".getBytes(StandardCharsets.US_ASCII);
    private static final int NONCE = 32;
    private static final int TAG_BITS = 128;
    /** Before the peer has shown it knows the key, and after. */
    private static final int MAX_FIRST_FRAME = 1 << 12;
    private static final int MAX_FRAME = 1 << 24;
    private static final int MAX_MESSAGE = 1 << 26;
    /** While a helper gets ready, which can mean fetching a datapack over a slow line. */
    private static final int PATIENT_MILLIS = 180_000;
    /** Once it works both sides send a ping every few seconds, so quiet means it is gone. */
    private static final int WORKING_MILLIS = 20_000;

    record Message(byte type, ByteBuffer body) {
    }

    private final Socket socket;
    private final DataInputStream in;
    private final DataOutputStream out;
    private final SecretKeySpec sendKey;
    private final SecretKeySpec receiveKey;
    private final Cipher sealer;
    private final Cipher opener;
    private final Deflater deflater;
    private final Inflater inflater = new Inflater(true);
    private final byte[] chunk = new byte[1 << 16];
    private long sent;
    private long received;
    private volatile long bytesReceived;

    Link(Socket socket, byte[] key, boolean server, int compression) throws IOException {
        this.socket = socket;
        socket.setTcpNoDelay(true);
        // What waits in here is out of sight of the queues that are steered by; keep it short,
        // but no shorter than a far helper needs to fill its line.
        socket.setSendBufferSize(1 << 19);
        socket.setSoTimeout(PATIENT_MILLIS);
        this.in = new DataInputStream(new BufferedInputStream(socket.getInputStream(), 1 << 16));
        this.out = new DataOutputStream(new BufferedOutputStream(socket.getOutputStream(), 1 << 16));
        byte[] mine = new byte[NONCE];
        new SecureRandom().nextBytes(mine);
        out.write(MAGIC);
        out.write(mine);
        out.flush();
        byte[] magic = in.readNBytes(MAGIC.length);
        if (!java.util.Arrays.equals(magic, MAGIC)) {
            throw new IOException("not an oxide share peer");
        }
        byte[] theirs = in.readNBytes(NONCE);
        if (theirs.length != NONCE) {
            throw new IOException("connection closed");
        }
        byte[] serverNonce = server ? mine : theirs;
        byte[] helperNonce = server ? theirs : mine;
        SecretKeySpec toHelper = derive(key, "server to helper", serverNonce, helperNonce);
        SecretKeySpec toServer = derive(key, "helper to server", serverNonce, helperNonce);
        this.sendKey = server ? toHelper : toServer;
        this.receiveKey = server ? toServer : toHelper;
        this.deflater = new Deflater(compression, true);
        try {
            this.sealer = Cipher.getInstance("AES/GCM/NoPadding");
            this.opener = Cipher.getInstance("AES/GCM/NoPadding");
        } catch (GeneralSecurityException e) {
            throw new IOException("AES-GCM is not available", e);
        }
    }

    private static SecretKeySpec derive(byte[] key, String purpose, byte[] server, byte[] helper) throws IOException {
        try {
            Mac mac = Mac.getInstance("HmacSHA256");
            mac.init(new SecretKeySpec(key, "HmacSHA256"));
            mac.update(purpose.getBytes(StandardCharsets.US_ASCII));
            mac.update(server);
            return new SecretKeySpec(mac.doFinal(helper), "AES");
        } catch (GeneralSecurityException e) {
            throw new IOException("HMAC-SHA256 is not available", e);
        }
    }

    /** A message's number is its nonce. Each direction has its own key, so none is used twice. */
    private static GCMParameterSpec nonce(long number) {
        return new GCMParameterSpec(TAG_BITS, ByteBuffer.allocate(12).putLong(4, number).array());
    }

    /** Sends a message; {@code more} leaves it in the buffer because another follows at once. */
    void send(int type, byte[] body, boolean more) throws IOException {
        ByteArrayOutputStream packed = new ByteArrayOutputStream(body.length / 4 + 64);
        deflate(new byte[] {(byte) type}, Deflater.NO_FLUSH, packed);
        deflate(body, Deflater.SYNC_FLUSH, packed);
        try {
            sealer.init(Cipher.ENCRYPT_MODE, sendKey, nonce(sent++));
            byte[] sealed = sealer.doFinal(packed.toByteArray());
            out.writeInt(sealed.length);
            out.write(sealed);
        } catch (GeneralSecurityException e) {
            throw new IOException("could not encrypt", e);
        }
        if (!more) {
            out.flush();
        }
    }

    private void deflate(byte[] data, int flush, ByteArrayOutputStream to) {
        deflater.setInput(data);
        int n;
        do {
            n = deflater.deflate(chunk, 0, chunk.length, flush);
            to.write(chunk, 0, n);
        } while (n == chunk.length || !deflater.needsInput());
    }

    private final byte[] inflated = new byte[1 << 16];

    Message receive() throws IOException {
        int length = in.readInt();
        if (length < TAG_BITS / 8 || length > (received == 0 ? MAX_FIRST_FRAME : MAX_FRAME)) {
            throw new IOException("bad frame length " + length);
        }
        byte[] sealed = in.readNBytes(length);
        if (sealed.length != length) {
            throw new IOException("connection closed");
        }
        bytesReceived += length;
        byte[] packed;
        try {
            opener.init(Cipher.DECRYPT_MODE, receiveKey, nonce(received++));
            packed = opener.doFinal(sealed);
        } catch (GeneralSecurityException e) {
            throw new IOException(received == 1 ? "the keys do not match" : "a message was tampered with", e);
        }
        ByteArrayOutputStream message = new ByteArrayOutputStream(Math.max(64, packed.length * 5));
        inflater.setInput(packed);
        try {
            int n;
            while ((n = inflater.inflate(inflated)) > 0) {
                message.write(inflated, 0, n);
                if (message.size() > MAX_MESSAGE) {
                    throw new IOException("message too large");
                }
            }
        } catch (DataFormatException e) {
            throw new IOException("bad message", e);
        }
        if (message.size() == 0) {
            throw new IOException("empty message");
        }
        ByteBuffer body = ByteBuffer.wrap(message.toByteArray());
        return new Message(body.get(), body);
    }

    /** Expect a message every few seconds from here on. */
    void working() throws IOException {
        socket.setSoTimeout(WORKING_MILLIS);
    }

    boolean isOpen() {
        return !socket.isClosed();
    }

    long bytesReceived() {
        return bytesReceived;
    }

    String peer() {
        return String.valueOf(socket.getRemoteSocketAddress());
    }

    @Override
    public void close() {
        try {
            socket.close();
        } catch (IOException ignored) {
            // Closing is all there is left to do with it.
        }
    }
}
