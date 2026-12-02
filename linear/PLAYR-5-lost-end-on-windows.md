# PLAYR-5: The end of a transfer is sometimes lost in a Windows test

Status: Done (the test was at fault: copied sockets were inherited by helper programs; fixed in the test)

`a_megabyte_each_way_arrives_whole_after_the_client_closed_its_half` (`tests/via_relay.rs`) often fails on Windows beside tests that kill helpers. It passes alone, with one thread, and in 21 of 21 runs on Linux.

Seen: the helper's read from the test website ends with WinError 10054. The relay then correctly reports a broken connection.

Ruled out: the reset-on-close setting in the helper, its 0.2 s polling, a plain transfer without the relay.
