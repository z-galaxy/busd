# A directory that an `<includedir>` lists

`directory.conf` is a directory, not a configuration file, but its name ends in `.conf`, so the
`<includedir>` of `includedir_with_directory.conf` lists it among the files that it includes, and
fails to read it.
