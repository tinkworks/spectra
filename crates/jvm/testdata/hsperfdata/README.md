Counters files of real JVMs, each beside what the same JDK's `jstat -gc` and `jstat -class`
printed for it while the JVM was stopped (`SIGSTOP`), so both saw the same values.

Captured 2026-12-25 on Ubuntu 24.04 (x86_64) with OpenJDK 8, 17, 21 and 25 and an allocation loop
(`java -Xmx64m -XX:+Use<GC>GC -cp . Churn`) started with an empty environment: copy
`/tmp/hsperfdata_<user>/<pid>`, then run jstat.
