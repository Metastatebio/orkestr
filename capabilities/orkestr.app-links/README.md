# Apps links overlay

The `bin/install` entry point validates a Host-owned source and atomically
replaces `app-links.json` in the selected Core data directory. It preserves a
private copy of the previous file and inherits the data directory's
ownership. The proposed capability uses the existing Apps page file
contract. Runtime binding of the Host paths and the required permission
review precede activation.
