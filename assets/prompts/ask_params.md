## questions
Questions to ask, in order. At most 2 per call.

## id
Stable id, unique within the call. Multi-question answers are keyed by it.

## question
The question shown to the user.

## detail
One or two plain sentences: why you ask, and what the answer decides. Give it whenever the user cannot tell from the question alone.

## picture
One picture that helps the user answer, as {path, caption}.

## picturePath
The picture file, relative to the chat's folder or absolute (png, jpg, jpeg, gif or webp).

## pictureCaption
Short caption shown under the picture.

## read
One file to read with the question, as {path, caption}. Markdown opens as a readable page; PDF, HTML and pictures are shown with it.

## readPath
The file to read, relative to the chat's folder or absolute (md, markdown, html, htm, pdf, png, jpg, jpeg, gif, webp or svg).

## readCaption
Short caption shown with the file.

## label
Short option text, unique within its question.

## description
Tradeoff shown under the option.

## multi
Let the user check several options instead of picking one.

## recommended
0-based index of the option to suggest. The UI marks it; do not write the suffix.
