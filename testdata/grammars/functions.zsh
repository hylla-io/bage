# Helpers.
greet() {
  print "hello $1"
}

function cdl {
  cd "$1" && ls
}

local name=$1
case "$name" in
  start) greet "$name" ;;
esac
