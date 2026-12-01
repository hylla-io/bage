module example.com/app

go 1.25.0

require (
	github.com/stretchr/testify v1.10.0
	golang.org/x/sync v0.12.0
)

replace example.com/old => ../old
