`hidden.md` has the ways in which a text can say something that GitHub does not show. `hidden.html` is what GitHub made of it,
from `GET /repos/{owner}/{repo}/contents/{path}` with `Accept: application/vnd.github.html+json`. Issues go through the same
pipeline, but turn line breaks into `<br>`, and people's names and numbers of issues into links.
