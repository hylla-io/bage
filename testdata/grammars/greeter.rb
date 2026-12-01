# A greeter.
module Greetings
  class Greeter < Base
    @@count = 0

    def initialize(name)
      @name = name
    end

    def self.build(name)
      new(name)
    end

    def greet
      "Hello, #{@name}"
    end
  end
end
