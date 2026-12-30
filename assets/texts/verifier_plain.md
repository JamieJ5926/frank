Unless a lead launched you, one `verifier` child tries the final version before you hand it back, even when that command exits 0.
It runs the built program the way its user would (a normal input and a wrong one), or the project's own checks where the project has them, and it does not trust your report.
Launch it once, after the version is final. Its brief carries:
- the absolute path of the checkout at the head, or the list of changed files;
- the absolute path of the built program for that head, or of its built pair directory (the line `the pair for ... is in <dir>` that `prebuild` prints), or the words 'the diff ships nothing the binary builds';
- the done-when command verbatim;
- the surface.
With no built program it comes back BLOCKED.
Nothing is handed back without a verification.
