package main

import (
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
)

func main() {
	var url string
	var filename string

	fmt.Println("URL for download: ")
	fmt.Scanln(&url)

	fmt.Println("Filename to save as: ")
	fmt.Scanln(&filename)

	fmt.Println()

	// get response struct
	res, err := http.Get(url)
	if err != nil {
		log.Fatal(err)
	}

	// defer closing of the body field
	defer res.Body.Close()

	// print headers (debug)
	fmt.Println("HEADERS:")
	res.Header.Write(os.Stdout)

	// 200 codes are fine
	// for > 299
	if res.StatusCode > 299 {
		body, _ := io.ReadAll(res.Body)
		log.Fatalf("GET failed with status code -- %d -- and \n body -- %s\n",
			res.StatusCode, body)
	}

	// create the file and defer its closing
	f, err := os.Create(filename)
	if err != nil {
		log.Fatal(err)
	}
	defer f.Close()

	// stream the data
	written, err := io.Copy(f, res.Body)
	if err != nil {
		log.Fatal(err)
	}

	fmt.Println("\n\ndownload job finished")
	fmt.Printf("response type: %s\n", res.Header.Get("Content-Type"))
	fmt.Printf("wrote %d bytes!\n", written)
}
