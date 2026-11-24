-- import: the surreal CLI refuses a file that does not start with OPTION IMPORT; this one does.
-- Under OPTION IMPORT the server skips field processing, so the ASSERT on priority is not checked.
OPTION IMPORT;
USE NS muster; USE DB main;
CREATE task:['uwb', 900] SET project = project:uwb, title = 'imported', priority = 5;
