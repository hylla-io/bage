# Tools.
function Get-Greeting {
    param([string]$Name)
    "Hello, $Name"
}

class Counter {
    [int]$Count = 0
    [void] Increment() {
        $this.Count++
    }
}
