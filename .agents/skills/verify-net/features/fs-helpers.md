# fs-helpers — verified
Drive: fsMkdirSync, fsWriteFileSync(path,"hello-fs"), fsExistsSync,
fsReadFileSync, fsUnlinkSync, fsRmdirSync in a tmp dir.
Observe: exists true→false after unlink; read returns Buffer-like object
(String(data) === "hello-fs"), not a string. Async variants not driven.
verified_sha: a74e684
