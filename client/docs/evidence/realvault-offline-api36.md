# RealVault offline instrumentation receipt

A retained offline API 36 Debug emulator run at client base `da3fa0c333a74a63420a8c3fe04e2fad34180c00` passed exactly 2/2 selected tests. The fresh vault stayed unconfigured, rejected synthetic inputs as expected, and wrote no header. An intentionally uninitialized AES-GCM cipher failed; the synthetic session key was zeroed and neither session preference was written.

Independent review verified the retained SHA-256 inventory, matched both retained APKs to hashes recorded from the installed base APKs before instrumentation, and matched the sole test source across build and run identity snapshots. The instrumentation results and teardown records agreed with a read-only host check: no recorded run processes, listeners, or emulator scratch remained. No rerun or device access was performed for verification.

Scope: synthetic local preconditions and failure-path wipe only. No hardware authentication, biometric success, or peer behavior was tested or established.
